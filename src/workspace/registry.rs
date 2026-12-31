//! Identity and crash-recoverable directory transitions for independent Git
//! repositories. Callers hold the project lock while reading or changing
//! records. The one exception is an add building its reserved graft: it
//! holds the graft lock, so no one else changes that record meanwhile, and
//! reads only that record. Records are replaced whole, never torn.
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs::{self, File},
    io,
    path::{Component, Path, PathBuf},
    time::SystemTime,
};
use uuid::Uuid;

use crate::{
    api::fault,
    cache::private_stage,
    git,
    landing::Plan,
    recovery::rename_exclusive,
    registry::{
        CACHE_OWNER, LEASE_SECS, Project, atomic, check_relocation_tree, dir, exists,
        is_reparse_point, now, open_lock, owned_directory, regular, validate_name,
    },
};

pub(super) const MARKER: &str = "graft-workspace.json";
const NAMESPACE: &str = "workspaces";
const LEGACY_MARKER: &str = "graft-independent.json";
const ARCHIVES: &str = ".retired";
/// Prefix of the private stage a new workspace or namespace is built in.
const PENDING: &str = ".pending-";
/// The prefix, inside the archives directory, of a graft whose files are
/// being deleted. It is set aside there first, on the same filesystem, so an
/// interrupted deletion is finished by the next one.
const DISCARDING: &str = ".discarding-";
/// The prefix, inside the archives directory, of a graft's ignored files
/// being deleted while the graft itself is kept.
pub(super) const IGNORED: &str = ".ignored-";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Pending,
    Active,
    Dropped,
    Landed,
}

impl Status {
    fn retired(self) -> bool {
        matches!(self, Self::Dropped | Self::Landed)
    }
}

/// What retiring a graft keeps of its files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Keep {
    /// Move the whole graft into its archive.
    Archive,
    /// Delete the graft's files; only its record stays, to rebuild it from.
    /// A graft whose creation never finished is archived instead. `seen` is
    /// the [`git_state`] the caller found nothing unique in, read before it
    /// looked: a graft whose state differs once set aside is archived
    /// instead, as a process outside Graft's locks changed it meanwhile.
    Nothing { seen: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    pub id: String,
    pub name: String,
    pub lease: String,
    pub base: Option<String>,
    pub branch: Option<String>,
    pub path: PathBuf,
    pub status: Status,
    pub plan: Option<Plan>,
    pub archive: Option<PathBuf>,
    pub locked: Option<String>,
    pub storage: Value,
    pub request: Value,
    pub port: u16,
    pub created: u64,
    pub heartbeat: u64,
    project: PathBuf,
    identity: Identity,
    // A failed spawn can be archived too. Its Git directory may be incomplete.
    initialized: bool,
    transition: Option<Transition>,
    previous: Vec<Retirement>,
    /// The graft HEAD that `remove --discard` archived after a merge had
    /// already landed an earlier tip: its later commits were never merged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unmerged_head: Option<String>,
    /// For an unfinished creation that a retry archived, the request's lease,
    /// which names the graft built in its place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    superseded_by: Option<String>,
    /// When the graft was archived. Records archived before Graft kept this
    /// have none; their last heartbeat stands in for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived: Option<u64>,
    /// Whether `archived` starts the graft's recovery period: set when this
    /// Graft retires it. A graft an earlier version retired has none until
    /// the first cleanup that sees it, which starts its period then.
    #[serde(default, skip_serializing_if = "is_false")]
    pub expiring: bool,
    /// The graft's HEAD when its files were deleted, to rebuild it at. None
    /// when its branch was unborn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// The lease of the graft a restore rebuilt from this deleted one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rebuilt: Option<String>,
}

fn is_false(value: &bool) -> bool {
    !value
}

impl Record {
    pub fn placing(&self) -> bool {
        matches!(self.transition, Some(Transition::Place { .. }))
    }

    /// The status a graft is being archived or deleted to, while it is not
    /// yet retired.
    pub fn retiring_to(&self) -> Option<Status> {
        match self.transition {
            Some(Transition::Retire { status, .. }) => Some(status),
            Some(Transition::Discard { status, .. }) if !self.status.retired() => Some(status),
            _ => None,
        }
    }

    /// A live record, or a retired one being restored, owns its name.
    fn holds_name(&self) -> bool {
        !self.status.retired() || matches!(self.transition, Some(Transition::Restore { .. }))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum Transition {
    Place {
        from: PathBuf,
    },
    Move {
        to: PathBuf,
    },
    Retire {
        status: Status,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<PathBuf>,
    },
    Restore {
        lease: String,
        port: u16,
    },
    /// Delete the graft's files: an active graft's checkout, or a retired
    /// graft's archive. They are set aside under the archives directory
    /// first; the record stays, retired to `status`, without an archive.
    Discard {
        status: Status,
        /// For an active graft, the [`git_state`] it was judged by.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seen: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Retirement {
    lease: String,
    status: Status,
    path: PathBuf,
    plan: Option<Plan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unmerged_head: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Identity {
    workspace: FileId,
    git: FileId,
}

/// A graft directory's identity. Records and namespace markers persist it;
/// [`FileId::names`] checks it so that it survives a reboot.
type FileId = crate::cache::FileIdentity;

#[cfg(unix)]
fn file_id(path: &Path) -> Result<FileId> {
    FileId::at(path, &owned_directory(path)?)
}

#[cfg(windows)]
fn file_id(path: &Path) -> Result<FileId> {
    let (volume, file) = crate::cache::windows_directory_id(path, "directory")?;
    Ok(FileId::windows(volume, file))
}

#[cfg(not(any(unix, windows)))]
fn file_id(_path: &Path) -> Result<FileId> {
    bail!("independent workspace identity is unsupported on this platform");
}

impl Identity {
    fn read(path: &Path) -> Result<Self> {
        Ok(Self {
            workspace: file_id(path)?,
            git: file_id(&path.join(".git"))?,
        })
    }

    /// Whether this recorded identity names the directories read as `current`.
    fn names(&self, current: &Self) -> bool {
        self.workspace.names(&current.workspace) && self.git.names(&current.git)
    }

    /// Whether `current` names the same directories and this identity is in
    /// an earlier form that writing `current` replaces, as in a record Graft
    /// 0.1.0 or the build before this one wrote.
    fn upgrades_to(&self, current: &Self) -> bool {
        self.names(current)
            && (self.workspace.upgrades_to(&current.workspace)
                || self.git.upgrades_to(&current.git))
    }
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Marker {
    project_id: String,
    project: PathBuf,
    common: PathBuf,
    id: String,
    name: String,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct NamespaceOwner {
    project_id: String,
    directory: FileId,
}

#[derive(Debug, Serialize)]
pub struct Summary {
    pub name: String,
    pub id: String,
    pub path: PathBuf,
    pub branch: Option<String>,
    pub base: Option<String>,
    pub status: Status,
    pub phase: &'static str,
    pub port: u16,
    pub created_at: u64,
    pub last_heartbeat: u64,
    pub expires_at: u64,
    pub locked: bool,
    pub available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archive_path: Option<PathBuf>,
    /// How a retired graft that can be restored comes back: `archive` from
    /// its archive, `rebuild` from its last commit once its files were
    /// deleted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restore: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receipt_id: Option<String>,
    pub storage: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
    /// Why prune could not check this graft, or could not verify that its
    /// checkout is the one it created. It was left as it is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// For prune, the archived unfinished attempts of the graft's request.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub archived_attempts: Vec<Value>,
    /// For prune, the report of the `pre-archive` hook it ran for the graft.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub hooks: Vec<Value>,
    /// For prune, how many disposable ignored paths it discarded from a
    /// graft it kept for its work, or with a preview would discard.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slimmed: Option<usize>,
    /// For `prune --archive-idle`, the lease that restores a graft it
    /// archived.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery_lease: Option<String>,
    /// For `prune --archive-idle`, why a graft kept for its work was not
    /// archived: `recently_active`, `in_use` or `activity_unverified`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_archived: Option<&'static str>,
}

fn summary(r: &Record, available: bool, reason: Option<&'static str>) -> Summary {
    let phase = match (&r.transition, r.status, r.plan.is_some()) {
        (Some(Transition::Move { .. }), _, _) => "moving",
        (Some(Transition::Retire { .. } | Transition::Discard { .. }), _, _) => "retiring",
        (Some(Transition::Restore { .. }), _, _) => "restoring",
        (_, Status::Pending, _) => "creating",
        (_, Status::Active, true) => "landing",
        (_, Status::Active, false) => "ready",
        (_, Status::Dropped, _) => "dropped",
        (_, Status::Landed, _) => "landed",
    };
    Summary {
        name: r.name.clone(),
        id: r.id.clone(),
        path: r.path.clone(),
        branch: r.branch.clone(),
        base: r.base.clone(),
        status: r.status,
        phase,
        port: r.port,
        created_at: r.created,
        last_heartbeat: r.heartbeat,
        expires_at: r.heartbeat.saturating_add(LEASE_SECS),
        locked: r.locked.is_some(),
        available,
        archive_path: r.archive.clone(),
        restore: None,
        receipt_id: r
            .status
            .retired()
            .then(|| format!("{}:{}", r.id, r.previous.len() + 1)),
        storage: r.storage.clone(),
        reason,
        error: None,
        archived_attempts: Vec::new(),
        hooks: Vec::new(),
        slimmed: None,
        recovery_lease: None,
        not_archived: None,
    }
}

fn canonical_uuid(s: &str) -> Result<&str> {
    ensure!(
        Uuid::parse_str(s)?.to_string() == s,
        "expected a canonical UUID"
    );
    Ok(s)
}

fn project_id(common: &Path) -> Result<String> {
    let state = common.join("graft");
    owned_directory(&state)?;
    let id = String::from_utf8(regular(&state.join("project-id"))?)?;
    canonical_uuid(&id)?;
    Ok(id)
}

pub(super) fn marked_dir(path: &Path, id: &str, create: bool) -> Result<()> {
    if create && !exists(path)? {
        let parent = path.parent().context("namespace has no parent")?;
        let stage = private_stage(parent, PENDING)?;
        let owner = NamespaceOwner {
            project_id: id.into(),
            directory: file_id(stage.path())?,
        };
        crate::registry::publish_marked_directory(stage, path, &serde_json::to_vec(&owner)?)?;
    }
    let metadata = owned_directory(path)?;
    #[cfg(unix)]
    let directory = {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            metadata.permissions().mode() & 0o077 == 0,
            "shared directory at {}",
            path.display()
        );
        FileId::at(path, &metadata)?
    };
    #[cfg(not(unix))]
    let directory = {
        let _ = metadata;
        file_id(path)?
    };
    let marker = path.join(CACHE_OWNER);
    let mut owner: NamespaceOwner = serde_json::from_slice(&regular(&marker)?)
        .with_context(|| format!("invalid workspace namespace marker at {}", path.display()))?;
    ensure!(
        owner.project_id == id && owner.directory.names(&directory),
        "graft namespace ownership is unverified at {}",
        path.display()
    );
    // A marker an earlier build wrote has a birth time or, on macOS, no volume
    // UUID. Rewrite it, so later checks compare the volume too. The marker
    // never changes otherwise, so racing commands write the same bytes; one
    // that cannot write it uses the old marker.
    if owner.directory.upgrades_to(&directory) {
        owner.directory = directory;
        let _ = crate::registry::atomic_ordered(&marker, &serde_json::to_vec(&owner)?);
    }
    Ok(())
}

fn state_dir(p: &Project, create: bool) -> Result<PathBuf> {
    p.require_private_state()?;
    let state = p.state.join(NAMESPACE);
    marked_dir(&state, p.id(), create)?;
    Ok(state)
}

fn workspaces(p: &Project, create: bool) -> Result<PathBuf> {
    p.root(create)?;
    ensure!(
        !exists(&p.root.join(".independent"))?,
        "legacy workspace data at {}",
        p.root.display()
    );
    Ok(p.root.clone())
}

fn validate_fresh_root(p: &Project) -> Result<()> {
    if exists(&p.root)? {
        workspaces(p, false)?;
        for entry in fs::read_dir(&p.root)? {
            ensure!(
                entry?.file_name() == CACHE_OWNER,
                "graft root contains preexisting data at {}",
                p.root.display()
            );
        }
    }
    Ok(())
}

fn record_directory(p: &Project, create: bool) -> Result<PathBuf> {
    let state = state_dir(p, create)?;
    let path = state.join("records");
    if create && !exists(&path)? {
        dir(&path)?;
        sync_directory(&state)?;
    } else {
        owned_directory(&path)?;
    }
    Ok(path)
}

pub(super) type WorkspaceLock = crate::registry::Held;

fn lock_in(state: &Path, name: &str) -> Result<WorkspaceLock> {
    let path = state.join("locks");
    dir(&path)?;
    try_lock(open_exclusive(&path.join(name), name)?, name)
}

/// Open a graft lock for exclusive use. On Windows a file lock ends when the
/// process that took it exits, even while a process it started still holds
/// the file open. So there the lock is also opened without sharing: while any
/// process holds it, such as one left running by `exec`, the graft is busy.
fn open_exclusive(path: &Path, name: &str) -> Result<File> {
    #[cfg(windows)]
    return crate::registry::open_lock_unshared(path)?.ok_or_else(|| busy(name));
    #[cfg(not(windows))]
    {
        let _ = name;
        open_lock(path)
    }
}

/// Serialize workspace subprocesses with lifecycle operations, without
/// holding the project lock throughout a subprocess.
pub(super) fn workspace_lock(p: &Project, name: &str) -> Result<WorkspaceLock> {
    validate_name(name)?;
    lock_in(&state_dir(p, false)?, name)
}

/// Hold the graft lock shared for `exec`. The caller passes the open file to
/// the process it starts, so the hold lasts while that process or any
/// descendant that kept the file open is running, even after `exec` returns.
/// Other `exec` calls share it; lifecycle operations, which need the lock
/// exclusively, report `workspace_busy` until the last holder exits.
pub(super) fn exec_lock(p: &Project, name: &str) -> Result<File> {
    validate_name(name)?;
    let path = state_dir(p, false)?.join("locks");
    dir(&path)?;
    let file = match open_lock(&path.join(name)) {
        Ok(file) => file,
        // A lifecycle operation holds the lock without sharing.
        #[cfg(windows)]
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(crate::registry::is_sharing_violation) =>
        {
            return Err(busy(name));
        }
        Err(error) => return Err(error),
    };
    match file.try_lock_shared() {
        Ok(()) => Ok(file),
        Err(fs::TryLockError::WouldBlock) => Err(busy(name)),
        Err(error) => Err(io::Error::from(error).into()),
    }
}

/// Another Graft command, or a process that `exec` started, holds the graft.
fn busy(name: &str) -> anyhow::Error {
    fault(
        "workspace_busy",
        format!(
            "Another Graft command, or a process started with exec, is using graft {name}. Wait for it to finish, or stop background jobs started with exec, then retry. Nothing was changed"
        ),
        json!({"name":name}),
    )
}

fn is_busy(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<crate::api::Fault>()
        .is_some_and(|fault| fault.code == "workspace_busy")
}

/// [`reserve_locked`] found another add of the same request building the
/// graft. The caller waits for it with [`wait_for_graft`], then reserves again.
#[derive(Debug)]
pub(super) struct Building;

impl std::fmt::Display for Building {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("another add of this request is building the graft")
    }
}

impl std::error::Error for Building {}

/// Wait until no process holds the graft lock of `name`. The caller must
/// hold no other lock: the holder may be an add that needs the project lock
/// to finish.
pub(super) fn wait_for_graft(p: &Project, name: &str) -> Result<()> {
    let path = state_dir(p, false)?.join("locks").join(name);
    // Windows opens graft locks unshared, so a waiter cannot block on one.
    #[cfg(windows)]
    loop {
        match open_exclusive(&path, name).and_then(|file| try_lock(file, name)) {
            Err(error) if is_busy(&error) => {
                std::thread::sleep(std::time::Duration::from_millis(50))
            }
            waited => return waited.map(drop),
        }
    }
    #[cfg(not(windows))]
    crate::registry::hold(&path, false).map(drop)
}

fn try_lock(file: File, name: &str) -> Result<WorkspaceLock> {
    match file.try_lock() {
        Ok(()) => Ok(crate::registry::Held(file)),
        Err(fs::TryLockError::WouldBlock) => Err(busy(name)),
        Err(error) => Err(io::Error::from(error).into()),
    }
}

fn marker(p: &Project, id: &str, name: &str) -> Marker {
    Marker {
        project_id: p.id().into(),
        project: p.repo.clone(),
        common: p.common.clone(),
        id: id.into(),
        name: name.into(),
    }
}

fn valid_branch(branch: &[u8]) -> bool {
    !branch.is_empty()
        && !branch.ends_with(b".")
        && !branch.windows(2).any(|pair| pair == b".." || pair == b"@{")
        && !branch
            .iter()
            .any(|byte| *byte <= b' ' || *byte == 0x7f || b"~^:?*[\\".contains(byte))
        && branch
            .split(|byte| *byte == b'/')
            .all(|part| !part.is_empty() && !part.starts_with(b".") && !part.ends_with(b".lock"))
}

fn validate_plan(plan: &Plan) -> Result<()> {
    ensure!(
        valid_branch(plan.target.as_bytes())
            && !plan.target.starts_with('-')
            && !plan.target.starts_with("refs/")
            && !plan.target.starts_with("graft/")
            && plan.target != "HEAD",
        "invalid workspace merge target"
    );
    git::checked_oid(&plan.old)?;
    git::checked_oid(&plan.new)?;
    git::checked_oid(&plan.tip)?;
    Ok(())
}

fn validate_path(path: &Path) -> Result<()> {
    ensure!(
        path.is_absolute()
            && path.file_name().is_some()
            && !path.components().any(|part| {
                part == Component::ParentDir || part.as_os_str().eq_ignore_ascii_case(".git")
            }),
        "invalid workspace path"
    );
    ensure!(
        !git::path_str(path)?.contains('\0'),
        "invalid workspace path"
    );
    Ok(())
}

/// Unmerged commits are only recorded beside the merge that did land.
fn validate_unmerged_head(head: Option<&str>, plan: Option<&Plan>) -> Result<()> {
    if let Some(head) = head {
        git::checked_oid(head)?;
        ensure!(
            plan.is_some_and(|plan| plan.tip != head),
            "invalid unmerged graft head"
        );
    }
    Ok(())
}

fn validate_record(r: &Record) -> Result<()> {
    canonical_uuid(&r.id)?;
    validate_name(&r.name)?;
    canonical_uuid(&r.lease)?;
    ensure!(r.project.is_absolute(), "invalid workspace primary path");
    validate_path(&r.path)?;
    if let Some(archive) = &r.archive {
        validate_path(archive)?;
    }
    if let Some(base) = &r.base {
        git::checked_oid(base)?;
    }
    if let Some(branch) = &r.branch {
        ensure!(valid_branch(branch.as_bytes()), "invalid workspace branch");
    }
    ensure!(
        r.branch.is_some() || r.base.is_some(),
        "graft has no starting ref"
    );
    if let Some(plan) = &r.plan {
        validate_plan(plan)?;
    }
    validate_unmerged_head(r.unmerged_head.as_deref(), r.plan.as_ref())?;
    ensure!(valid_port(r.port), "invalid workspace port");
    ensure!(
        match r.status {
            Status::Pending => !r.initialized && r.plan.is_none() && r.locked.is_none(),
            Status::Active => r.initialized,
            Status::Dropped => r.plan.is_none() && r.locked.is_none(),
            Status::Landed => r.initialized && r.plan.is_some() && r.locked.is_none(),
        },
        "invalid workspace lifecycle state"
    );
    if let Some(lease) = &r.superseded_by {
        ensure!(
            canonical_uuid(lease)? != r.lease,
            "invalid superseding workspace lease"
        );
    }
    if let Some(head) = &r.head {
        git::checked_oid(head)?;
    }
    // Only a graft whose files were deleted is rebuilt by a restore.
    if let Some(lease) = &r.rebuilt {
        ensure!(
            canonical_uuid(lease)? != r.lease
                && r.status.retired()
                && r.archive.is_none()
                && r.transition.is_none(),
            "invalid rebuilt workspace lease"
        );
    }
    let mut leases = HashSet::new();
    for prior in &r.previous {
        validate_path(&prior.path)?;
        ensure!(
            prior.status.retired() && (prior.status == Status::Landed) == prior.plan.is_some(),
            "invalid workspace retirement receipt"
        );
        ensure!(
            prior.lease != r.lease && leases.insert(canonical_uuid(&prior.lease)?),
            "duplicate workspace lease"
        );
        if let Some(plan) = &prior.plan {
            validate_plan(plan)?;
        }
        validate_unmerged_head(prior.unmerged_head.as_deref(), prior.plan.as_ref())?;
    }
    // A retired graft has an archive unless its files were deleted. An
    // archive or restore in progress has one; a discard has one only while
    // it deletes an archive.
    ensure!(
        match &r.transition {
            Some(Transition::Retire { .. } | Transition::Restore { .. }) => r.archive.is_some(),
            Some(Transition::Discard { .. }) => r.archive.is_some() == r.status.retired(),
            Some(Transition::Place { .. } | Transition::Move { .. }) | None => {
                r.archive.is_none() || r.status.retired()
            }
        },
        "graft archive does not match its journal phase"
    );
    match &r.transition {
        Some(Transition::Place { from }) => {
            validate_path(from)?;
            ensure!(
                r.status == Status::Pending && from != &r.path,
                "invalid placement journal"
            );
        }
        Some(Transition::Move { to }) => {
            validate_path(to)?;
            ensure!(
                !r.status.retired()
                    && r.plan.is_none()
                    && r.locked.is_none()
                    && !overlaps(&r.path, to),
                "invalid move journal"
            );
        }
        Some(Transition::Retire { status, from }) => {
            if let Some(from) = from {
                validate_path(from)?;
            }
            ensure!(
                !r.status.retired()
                    && status.retired()
                    && r.locked.is_none()
                    && (*status == Status::Landed) == r.plan.is_some()
                    && (from.is_none() || r.status == Status::Pending),
                "invalid retirement journal"
            );
        }
        Some(Transition::Discard { status, .. }) => {
            ensure!(
                status.retired()
                    && r.locked.is_none()
                    && (*status == Status::Landed) == r.plan.is_some()
                    && match r.status {
                        Status::Active => true,
                        retired if retired.retired() => retired == *status,
                        _ => false,
                    },
                "invalid discard journal"
            );
        }
        Some(Transition::Restore { lease, port }) => {
            ensure!(
                r.status.retired()
                    && valid_port(*port)
                    && lease != &r.lease
                    && leases.insert(canonical_uuid(lease)?),
                "invalid restore journal"
            );
        }
        None => {}
    }
    Ok(())
}

fn read_record(directory: &Path, id: &str) -> Result<Record> {
    canonical_uuid(id)?;
    let r: Record = serde_json::from_slice(&regular(&directory.join(format!("{id}.json")))?)
        .context("invalid workspace record")?;
    ensure!(r.id == id, "graft record ID mismatch");
    validate_record(&r)?;
    Ok(r)
}

/// A record file Graft cannot use. Graft never rewrites, moves or deletes it:
/// commands report it, keep it out of prune and refuse to act on its name,
/// and every other graft keeps working.
#[derive(Debug, Clone, Serialize)]
pub struct DamagedRecord {
    pub file: PathBuf,
    /// The graft name the file claims, when it can be read at all.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub error: String,
    /// Leases and ports the file claims, so a new graft never reuses them.
    #[serde(skip)]
    leases: Vec<String>,
    #[serde(skip)]
    ports: Vec<u16>,
}

impl DamagedRecord {
    fn new(file: PathBuf, error: &anyhow::Error) -> Self {
        // Read the claims leniently: the file failed validation as a whole.
        let value = fs::read(&file)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .unwrap_or(Value::Null);
        let text = |value: &Value| value.as_str().map(str::to_owned);
        let mut leases: Vec<String> = [
            &value["lease"],
            &value["transition"]["lease"],
            &value["superseded_by"],
        ]
        .into_iter()
        .filter_map(text)
        .collect();
        if let Some(previous) = value["previous"].as_array() {
            leases.extend(previous.iter().filter_map(|old| text(&old["lease"])));
        }
        let ports = [&value["port"], &value["transition"]["port"]]
            .into_iter()
            .filter_map(|port| port.as_u64().and_then(|port| u16::try_from(port).ok()))
            .collect();
        Self {
            file,
            name: text(&value["name"]),
            error: format!("{error:#}"),
            leases,
            ports,
        }
    }

    fn fault(&self, name: &str) -> anyhow::Error {
        let owner = match &self.name {
            Some(_) => format!("The record of graft {name} is damaged"),
            None => format!("A damaged graft record may belong to graft {name}"),
        };
        fault(
            "record_damaged",
            format!(
                "{owner}: {}. Graft left {} and the graft's files unchanged; repair or move that file to continue. Other grafts are unaffected",
                self.error,
                self.file.display()
            ),
            json!({"name":name,"file":self.file,"error":self.error}),
        )
    }
}

/// Every record of a project: the usable ones and the damaged files.
struct Registry {
    records: Vec<Record>,
    damaged: Vec<DamagedRecord>,
}

impl Registry {
    /// A damaged record that names this graft. Its state is unknown, so
    /// nothing may act on the name until someone repairs the file.
    fn damaged_name(&self, name: &str) -> Result<()> {
        match self
            .damaged
            .iter()
            .find(|d| d.name.as_deref() == Some(name))
        {
            Some(damaged) => Err(damaged.fault(name)),
            None => Ok(()),
        }
    }

    /// The error for a name no usable record holds. A damaged file whose
    /// name cannot be read may be the graft that was asked for.
    fn missing(&self, name: &str, otherwise: anyhow::Error) -> anyhow::Error {
        match self.damaged.iter().find(|d| d.name.is_none()) {
            Some(damaged) => damaged.fault(name),
            None => otherwise,
        }
    }

    fn current(&self, name: &str) -> Option<&Record> {
        current(&self.records, name)
    }
}

fn records(p: &Project) -> Result<Vec<Record>> {
    Ok(scan(p)?.records)
}

/// Read every record. A file that cannot be read or validated, and every
/// record in a conflict between files, is set aside as damaged instead of
/// failing the whole project.
fn scan(p: &Project) -> Result<Registry> {
    let mut registry = Registry {
        records: vec![],
        damaged: vec![],
    };
    if !exists(&p.state.join(NAMESPACE))? {
        ensure!(
            !p.has_legacy_workspace_records()?,
            "legacy workspace records at {}",
            p.state.display()
        );
        return Ok(registry);
    }
    let directory = state_dir(p, false)?.join("records");
    if !exists(&directory)? {
        return Ok(registry);
    }
    owned_directory(&directory)?;
    let mut found = Vec::new();
    // Primaries named by readable records that are not this one.
    let mut elsewhere = std::collections::BTreeSet::new();
    let mut here = false;
    for entry in fs::read_dir(&directory)? {
        let name = entry?.file_name();
        if let Some(id) = name.to_str().and_then(|name| name.strip_suffix(".json"))
            && canonical_uuid(id).is_ok()
        {
            let file = directory.join(&name);
            let read = read_record(&directory, id);
            if let Ok(r) = &read {
                if r.project == p.repo {
                    here = true;
                } else {
                    elsewhere.insert(r.project.clone());
                }
            }
            match read.and_then(|r| check_record(p, &r).map(|()| r)) {
                Ok(r) => found.push((file, r)),
                Err(error) => registry.damaged.push(DamagedRecord::new(file, &error)),
            }
        }
    }
    // When no record names this primary and they all name one other path,
    // the primary itself was moved or copied. Reporting each record as
    // damaged would invite someone to edit or move them, and new grafts
    // would start beside the wrong path, so every command stops instead and
    // nothing is written until the primary is back where its records say.
    if !here && elsewhere.len() == 1 {
        let recorded = elsewhere.pop_first().unwrap_or_default();
        return Err(fault(
            "primary_moved",
            format!(
                "Graft records belong to a different primary at {}. This primary is at {}. Graft changed nothing; move the primary back to {} to reach its grafts and archives",
                recorded.display(),
                p.repo.display(),
                recorded.display()
            ),
            json!({"recorded_primary":recorded,"primary":p.repo,"records":directory}),
        ));
    }
    // Leases, live ports and live names must be unique across files. When
    // two files disagree, neither can be trusted, so both are set aside.
    let mut leases: std::collections::HashMap<&str, Vec<usize>> = Default::default();
    let mut ports: std::collections::HashMap<u16, Vec<usize>> = Default::default();
    let mut names: std::collections::HashMap<&str, Vec<usize>> = Default::default();
    for (index, (_, r)) in found.iter().enumerate() {
        let restore = match &r.transition {
            Some(Transition::Restore { lease, port }) => Some((lease.as_str(), *port)),
            _ => None,
        };
        let claimed = std::iter::once(r.lease.as_str())
            .chain(r.previous.iter().map(|old| old.lease.as_str()))
            .chain(restore.map(|(lease, _)| lease));
        for lease in claimed {
            leases.entry(lease).or_default().push(index);
        }
        if let Some((_, port)) = restore {
            ports.entry(port).or_default().push(index);
        } else if !r.status.retired() {
            ports.entry(r.port).or_default().push(index);
        }
        if r.holds_name() {
            names.entry(r.name.as_str()).or_default().push(index);
        }
    }
    let damaged_leases: HashSet<&str> = registry
        .damaged
        .iter()
        .flat_map(|d| d.leases.iter().map(String::as_str))
        .collect();
    let mut conflicts: std::collections::BTreeMap<usize, &'static str> = Default::default();
    for (lease, holders) in &leases {
        if holders.len() > 1 || damaged_leases.contains(lease) {
            for &index in holders {
                conflicts.insert(index, "duplicate workspace lease");
            }
        }
    }
    for holders in ports.values().filter(|holders| holders.len() > 1) {
        for &index in holders {
            conflicts
                .entry(index)
                .or_insert("duplicate live workspace port");
        }
    }
    for holders in names.values().filter(|holders| holders.len() > 1) {
        for &index in holders {
            conflicts
                .entry(index)
                .or_insert("multiple live records for one graft name");
        }
    }
    for (index, (file, r)) in found.into_iter().enumerate() {
        match conflicts.get(&index) {
            Some(reason) => {
                let mut damaged = DamagedRecord::new(file, &anyhow::anyhow!(*reason));
                damaged.name = Some(r.name);
                registry.damaged.push(damaged);
            }
            None => registry.records.push(r),
        }
    }
    for r in &mut registry.records {
        upgrade_identity(&p.root, &directory, r);
    }
    registry
        .records
        .sort_by(|a, b| (&a.name, a.created, &a.id).cmp(&(&b.name, b.created, &b.id)));
    registry.damaged.sort_by(|a, b| a.file.cmp(&b.file));
    Ok(registry)
}

#[cfg(test)]
thread_local! {
    /// Runs once in [`upgrade_identity`] before it takes the graft lock.
    static BEFORE_UPGRADE_LOCK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Rewrite the identities of a graft's directories in a record an earlier
/// build wrote, with a birth time or, on macOS, without the volume UUID.
/// Such a record still verifies on its inodes (see
/// [`crate::cache::FileIdentity::names`]); this makes later checks compare
/// the volume as well and drops the birth time. It is rewritten only
/// where the directories are found unchanged, under the project lock and the
/// graft's lock: a graft being built holds that lock and writes its record
/// without the project lock. Anything that stands in the way, such as a
/// graft lock held elsewhere, leaves the record for a later command.
fn upgrade_identity(root: &Path, directory: &Path, r: &mut Record) {
    if !cfg!(unix) || r.identity.workspace.is_current() && r.identity.git.is_current() {
        return;
    }
    // Most records need nothing; only those that do take the graft lock.
    if upgraded_identity(root, r).is_none() {
        return;
    }
    #[cfg(test)]
    BEFORE_UPGRADE_LOCK.with_borrow_mut(|hook| hook.take().map(|hook| hook()));
    let upgraded = (|| -> Result<Identity> {
        let state = directory.parent().context("records have no parent")?;
        let _lock = lock_in(state, &r.name)?;
        let mut live = read_record(directory, &r.id)?;
        // Rewrite only the record this command read; one that changed is
        // checked again by the next command.
        ensure!(
            serde_json::to_value(&live)? == serde_json::to_value(&*r)?,
            "graft record changed"
        );
        // Read the directories again under the lock: one moved or replaced
        // since the read above is left for a later command.
        let current = upgraded_identity(root, &live).context("graft directories changed")?;
        live.identity = current.clone();
        write_record(directory, &live)?;
        Ok(current)
    })();
    if let Ok(current) = upgraded {
        r.identity = current;
    }
}

/// The identity of the directories at a path where `r` can hold them, in the
/// current form, when `r`'s identity names them in an earlier form. `root`
/// is the directory grafts are made in.
fn upgraded_identity(root: &Path, r: &Record) -> Option<Identity> {
    let aside = root.join(ARCHIVES).join(discarding_name(r));
    let mut paths = vec![&r.path];
    paths.extend(&r.archive);
    match &r.transition {
        Some(Transition::Move { to }) => paths.push(to),
        Some(Transition::Discard { .. }) => paths.push(&aside),
        Some(
            Transition::Place { from }
            | Transition::Retire {
                from: Some(from), ..
            },
        ) => paths.push(from),
        _ => (),
    }
    paths.into_iter().find_map(|path| {
        Identity::read(path)
            .ok()
            .filter(|current| r.identity.upgrades_to(current))
    })
}

/// Checks of one record against its project, beyond its own format.
fn check_record(p: &Project, r: &Record) -> Result<()> {
    ensure!(
        r.project == p.repo,
        "graft record belongs to a different primary"
    );
    if let Some(path) = &r.archive {
        ensure!(
            path == &p.root.join(ARCHIVES).join(&r.id),
            "invalid workspace archive path"
        );
    }
    if let Some(
        Transition::Place { from }
        | Transition::Retire {
            from: Some(from), ..
        },
    ) = &r.transition
    {
        placement_source(&p.root, r, from)?;
    }
    Ok(())
}

/// Every damaged record file of the project, for `list` and `prune`.
pub fn damaged(p: &Project) -> Result<Vec<DamagedRecord>> {
    Ok(scan(p)?.damaged)
}

fn current<'a>(records: &'a [Record], name: &str) -> Option<&'a Record> {
    records.iter().find(|r| r.name == name && r.holds_name())
}

fn not_found(name: &str) -> anyhow::Error {
    fault("not_found", format!("No graft named {name}"), Value::Null)
}

fn bad_lease(name: &str) -> anyhow::Error {
    fault(
        "lease_mismatch",
        "The workspace lease does not match",
        json!({"name":name}),
    )
}

/// The lease belongs to a graft that is now archived, or whose files were
/// deleted. Say so, and how to get the work back, so an agent does not
/// abandon it. The lease is not repeated.
fn archived(r: &Record, name_in_use: bool, rebuilt: Rebuilt) -> anyhow::Error {
    let (by, archived_by) = match (r.status, &r.unmerged_head) {
        (Status::Landed, None) => ("merge", "merge"),
        (Status::Landed, Some(_)) => ("remove --discard after an earlier merge", "remove"),
        _ => ("remove", "remove_or_prune"),
    };
    let details = |files: &str, archive: Option<&PathBuf>| {
        json!({"name":r.name,"archived_by":archived_by,"archive_path":archive,
            "name_in_use":name_in_use,"files":files})
    };
    // An archive being deleted is already gone as far as the agent is concerned.
    if r.archive.is_none() || matches!(r.transition, Some(Transition::Discard { .. })) {
        let how = if archived_by == "merge" {
            "merged"
        } else {
            "removed"
        };
        let next = if rebuilt != Rebuilt::Open {
            "It was already restored; use the lease that restore returned".to_owned()
        } else if name_in_use {
            format!(
                "Another graft now uses the name {0}; merge or remove that graft first, then run `git graft restore {0} --lease <this lease>` (MCP: graft_restore) to rebuild it from its last commit",
                r.name
            )
        } else {
            format!(
                "Run `git graft restore {} --lease <this lease>` (MCP: graft_restore) to rebuild it from its last commit",
                r.name
            )
        };
        return fault(
            "graft_archived",
            format!(
                "Graft {} was {how} and its files were deleted. {next}",
                r.name
            ),
            details("deleted", None),
        );
    }
    let next = if name_in_use {
        format!(
            "Another graft now uses the name {0}; archive that graft first, then run `git graft restore {0} --lease <this lease>` (MCP: graft_restore) to reopen this one",
            r.name
        )
    } else {
        format!(
            "Run `git graft restore {} --lease <this lease>` (MCP: graft_restore) to reopen it",
            r.name
        )
    };
    fault(
        "graft_archived",
        format!(
            "Graft {} was archived by {by}. Its files, commits and stashes are kept in the archive. {next}",
            r.name
        ),
        details("archived", r.archive.as_ref()),
    )
}

/// The archive holds a creation that never finished. Graft never rebuilds it
/// or adopts its files, which it cannot tell from a partial checkout.
fn unfinished_creation(r: &Record) -> anyhow::Error {
    fault(
        "unfinished_creation",
        format!(
            "Graft {} was archived before its creation finished, so it cannot be restored. Its files are kept in the archive exactly as they were: copy what you need from there, or run add again",
            r.name
        ),
        json!({"name":r.name,"archive_path":r.archive}),
    )
}

pub fn load(p: &Project, name: &str) -> Result<Record> {
    validate_name(name)?;
    let registry = scan(p)?;
    registry.damaged_name(name)?;
    registry
        .current(name)
        .cloned()
        .ok_or_else(|| registry.missing(name, not_found(name)))
}

pub fn authenticate(p: &Project, name: &str, lease: &str) -> Result<Record> {
    validate_name(name)?;
    let registry = scan(p)?;
    registry.damaged_name(name)?;
    let live = registry.current(name);
    if let Some(r) = live
        && r.lease == lease
        && !r.status.retired()
    {
        return Ok(r.clone());
    }
    if let Some(r) = registry
        .records
        .iter()
        .find(|r| r.name == name && r.lease == lease && r.status.retired())
    {
        let name_in_use = live.is_some_and(|live| live.id != r.id && !rebuild_attempt(r, live));
        return Err(archived(
            r,
            name_in_use,
            rebuilt_state(&registry.records, r),
        ));
    }
    Err(match live {
        Some(_) => bad_lease(name),
        None => registry.missing(name, not_found(name)),
    })
}

pub fn load_retired(p: &Project, name: &str, lease: &str) -> Result<Record> {
    validate_name(name)?;
    let registry = scan(p)?;
    registry.damaged_name(name)?;
    for mut r in registry.records.iter().filter(|r| r.name == name).cloned() {
        if r.lease == lease && r.status.retired() {
            return Ok(r);
        }
        if let Some(receipt) = r.previous.iter().find(|old| old.lease == lease) {
            r.lease = receipt.lease.clone();
            r.status = receipt.status;
            r.path = receipt.path.clone();
            r.plan = receipt.plan.clone();
            r.unmerged_head = receipt.unmerged_head.clone();
            r.archive = None;
            r.transition = None;
            return Ok(r);
        }
    }
    Err(registry.missing(name, bad_lease(name)))
}

fn persist(p: &Project, r: &Record) -> Result<()> {
    write_record(&record_directory(p, false)?, r)
}

/// Let the lease of the graft `name` run out, so `prune` finds it expired.
#[cfg(all(test, unix))]
pub(super) fn expire(p: &Project, name: &str) -> Result<()> {
    let mut r = load(p, name)?;
    r.heartbeat = 0;
    persist(p, &r)
}

fn write_record(directory: &Path, r: &Record) -> Result<()> {
    store_record(directory, r, atomic)
}

/// [`write_record`] during a reservation: ordered before the steps that
/// follow, and made durable with them when [`finish`] writes the record.
fn order_record(directory: &Path, r: &Record) -> Result<()> {
    store_record(directory, r, crate::registry::atomic_ordered)
}

fn store_record(directory: &Path, r: &Record, write: fn(&Path, &[u8]) -> Result<()>) -> Result<()> {
    validate_record(r)?;
    let path = directory.join(format!("{}.json", r.id));
    ensure!(absent_or_regular(&path)?, "graft record path is occupied");
    write(&path, &serde_json::to_vec(r)?)
}

/// Whether `path` is missing or an ordinary file reached without a link.
fn absent_or_regular(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(metadata.is_file() && !is_reparse_point(&metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error.into()),
    }
}

/// Persist runtime data or a merge plan on the current generation.
pub fn save(p: &Project, r: &Record) -> Result<()> {
    let directory = record_directory(p, false)?;
    let mut live = read_record(&directory, &r.id)?;
    ensure!(
        live.name == r.name
            && live.lease == r.lease
            && live.path == r.path
            && live.status == r.status
            && live.project == p.repo
            && live.transition.is_none()
            && !live.status.retired(),
        "stale independent workspace record"
    );
    live.plan.clone_from(&r.plan);
    live.storage.clone_from(&r.storage);
    live.heartbeat = live.heartbeat.max(r.heartbeat);
    write_record(&directory, &live)
}

fn verify_at(
    path: &Path,
    identity: &Identity,
    expected: &Marker,
    initialized: bool,
) -> Result<Option<usize>> {
    ensure!(
        dunce::canonicalize(path)? == path,
        "graft path traverses an alias at {}",
        path.display()
    );
    ensure!(
        identity.names(&Identity::read(path)?),
        "graft directory was replaced at {}",
        path.display()
    );
    let admin = path.join(".git");
    let actual: Marker = serde_json::from_slice(&regular(&admin.join(MARKER))?)?;
    ensure!(actual == *expected, "graft ownership marker does not match");
    ensure!(
        !exists(&admin.join("commondir"))?,
        "graft uses an external Git common directory"
    );
    if !initialized {
        return Ok(None);
    }
    let objects = admin.join("objects");
    owned_directory(&objects)?;
    for name in ["objects/info", "objects/pack", "refs", "logs"] {
        let directory = admin.join(name);
        if exists(&directory)? {
            owned_directory(&directory)?;
        }
    }
    for name in ["config", "config.worktree", "index", "packed-refs"] {
        let file = admin.join(name);
        ensure!(
            absent_or_regular(&file)?,
            "workspace Git metadata is redirected at {}",
            file.display()
        );
    }
    ensure!(
        !exists(&objects.join("info/alternates"))?,
        "graft depends on an external Git object store"
    );
    let raw = regular(&admin.join("HEAD"))?;
    let head = without_line_ending(&raw);
    if head == b"ref: refs/heads/.invalid" {
        return verify_reftable_head(path, &admin);
    }
    if let Some(branch) = head.strip_prefix(b"ref: refs/heads/") {
        ensure!(valid_branch(branch), "graft has an invalid Git HEAD");
        Ok(None)
    } else {
        ensure!(
            matches!(head.len(), 40 | 64)
                && head.iter().all(u8::is_ascii_hexdigit)
                && head.iter().any(|byte| *byte != b'0'),
            "graft has an invalid Git HEAD"
        );
        Ok(Some(head.len()))
    }
}

fn without_line_ending(bytes: &[u8]) -> &[u8] {
    bytes
        .strip_suffix(b"\r\n")
        .or_else(|| bytes.strip_suffix(b"\n"))
        .unwrap_or(bytes)
}

fn verify_reftable_head(path: &Path, admin: &Path) -> Result<Option<usize>> {
    // Reftable keeps the real HEAD in the ref store and leaves this sentinel
    // in the file where older Git versions expect the files-backend HEAD.
    let table = admin.join("reftable");
    owned_directory(&table)?;
    regular(&table.join("tables.list"))?;
    let head = git::raw(
        path,
        &[
            "--git-dir=.git",
            "symbolic-ref",
            "--quiet",
            "--no-recurse",
            "HEAD",
        ],
    )?;
    match head.status.code() {
        Some(0) => {
            ensure!(
                without_line_ending(&head.stdout)
                    .strip_prefix(b"refs/heads/")
                    .is_some_and(valid_branch),
                "graft has an invalid reftable Git HEAD"
            );
            Ok(None)
        }
        Some(1) => {
            let oid = git::text(
                path,
                &["--git-dir=.git", "rev-parse", "--verify", "HEAD^{commit}"],
            )?;
            Ok(Some(git::checked_oid(&oid)?.len()))
        }
        _ => bail!("cannot verify reftable Git HEAD"),
    }
}

fn verify_endpoint(p: &Project, r: &Record, path: &Path) -> Result<Option<usize>> {
    verify_at(path, &r.identity, &marker(p, &r.id, &r.name), r.initialized)
}

/// Verify the workspace identity at `path` and, once Git is initialized,
/// that Git resolves its working directory there.
fn verify_checkout(p: &Project, r: &Record, path: &Path) -> Result<()> {
    let detached = verify_endpoint(p, r, path)?;
    if r.initialized {
        verify_git_location(path, detached)?;
    }
    Ok(())
}

fn registered_path(p: &Project, name: &str, path: &Path) -> Result<()> {
    validate_path(path)?;
    ensure!(
        !overlaps(path, &p.repo) && !overlaps(path, &p.common),
        "graft path overlaps the primary repository"
    );
    if overlaps(path, &p.root) {
        ensure!(
            path == workspaces(p, false)?.join(name),
            "invalid managed workspace path"
        );
    }
    Ok(())
}

fn verify_current(p: &Project, r: &Record) -> Result<()> {
    ensure!(
        r.project == p.repo && !r.status.retired() && r.transition.is_none(),
        "graft lifecycle transition requires recovery"
    );
    registered_path(p, &r.name, &r.path)?;
    verify_checkout(p, r, &r.path)
}

fn matching_record(directory: &Path, r: &Record) -> Result<Record> {
    let stored = read_record(directory, &r.id)?;
    ensure!(
        stored.name == r.name
            && stored.lease == r.lease
            && stored.path == r.path
            && stored.status == r.status,
        "stale workspace record"
    );
    Ok(stored)
}

/// Verify the authoritative record and its Git directory without rescanning history.
pub fn verify(p: &Project, r: &Record) -> Result<()> {
    let stored = matching_record(&record_directory(p, false)?, r)?;
    verify_current(p, &stored)
}

fn verify_git_location(path: &Path, detached: Option<usize>) -> Result<()> {
    // Explicitly select the already verified .git directory. This prevents
    // discovery from substituting an enclosing repository and still permits
    // Git to report the effective working directory from its own config.
    let output = git::text(
        path,
        &[
            "--git-dir=.git",
            "rev-parse",
            "--show-object-format",
            "--show-toplevel",
        ],
    )?;
    let (format, worktree) = output
        .split_once('\n')
        .context("incomplete Git workspace location")?;
    ensure!(
        dunce::canonicalize(worktree)? == path,
        "Git working directory differs from the registered workspace"
    );
    let oid_len = match format.trim_end_matches('\r') {
        "sha1" => 40,
        "sha256" => 64,
        _ => bail!("graft has an unsupported Git object format"),
    };
    ensure!(
        detached.is_none_or(|len| len == oid_len),
        "graft has an invalid Git HEAD"
    );
    Ok(())
}

#[derive(Clone)]
pub struct Location {
    pub project: PathBuf,
    pub name: String,
    pub id: String,
}

/// Discover the primary and workspace identity from a checkout or its child.
pub fn discover(path: &Path) -> Result<Option<Location>> {
    let canonical = dunce::canonicalize(path)?;
    for path in canonical.ancestors() {
        let admin = path.join(".git");
        let metadata = match fs::symlink_metadata(&admin) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if !metadata.is_dir() || is_reparse_point(&metadata) {
            return Ok(None);
        }
        ensure!(
            !exists(&admin.join(LEGACY_MARKER))?,
            "legacy workspace marker at {}",
            path.display()
        );
        let marker_path = admin.join(MARKER);
        if !exists(&marker_path)? {
            return Ok(None);
        }
        let m: Marker = serde_json::from_slice(&regular(&marker_path)?)?;
        ensure!(
            dunce::canonicalize(&m.project)? == m.project
                && dunce::canonicalize(&m.common)? == m.common
                && project_id(&m.common)? == m.project_id,
            "independent workspace primary identity does not match"
        );
        let state = m.common.join("graft").join(NAMESPACE);
        marked_dir(&state, &m.project_id, false)?;
        let directory = state.join("records");
        owned_directory(&directory)?;
        let r = read_record(&directory, &m.id)?;
        ensure!(
            r.name == m.name && r.project == m.project,
            "graft marker does not match the registry"
        );
        // After a filesystem rename the invoking shell can already be in the
        // new location. Route it to the project so the operation can replay.
        let transition_path = match &r.transition {
            Some(Transition::Move { to }) => Some(to),
            Some(Transition::Retire { .. }) => r.archive.as_ref(),
            _ => None,
        };
        // During a discard the shell can be in the graft's set-aside path.
        let aside = matches!(r.transition, Some(Transition::Discard { .. }))
            && path
                .file_name()
                .is_some_and(|name| name.to_str() == Some(discarding_name(&r).as_str()));
        ensure!(
            r.path == path
                || transition_path.is_some_and(|destination| destination == path)
                || r.archive.as_deref() == Some(path)
                || aside,
            "graft path does not match the registry; run repair from the primary"
        );
        if aside {
            let archives = path
                .parent()
                .filter(|archives| archives.file_name().is_some_and(|name| name == ARCHIVES))
                .context("invalid graft set-aside path")?;
            marked_dir(archives, &m.project_id, false)?;
        }
        if r.archive.as_deref() == Some(path) {
            let archives = path
                .parent()
                .context("missing workspace archive directory")?;
            ensure!(
                archives.file_name().is_some_and(|name| name == ARCHIVES)
                    && path.file_name().is_some_and(|id| id == r.id.as_str()),
                "invalid workspace archive path"
            );
            marked_dir(archives, &m.project_id, false)?;
        }
        verify_at(path, &r.identity, &m, r.initialized)?;
        return Ok(Some(Location {
            project: m.project,
            name: m.name,
            id: m.id,
        }));
    }
    Ok(None)
}

fn candidate_path(path: &Path) -> Result<PathBuf> {
    validate_path(path)?;
    let name = path
        .file_name()
        .context("graft destination must name a directory")?;
    let parent = path
        .parent()
        .context("missing workspace destination parent")?;
    let result = dunce::canonicalize(parent)?.join(name);
    ensure!(
        result == path,
        "graft destination must use its canonical parent"
    );
    #[cfg(windows)]
    {
        let name = name.to_str().context("graft destination must be UTF-8")?;
        ensure!(
            !name.ends_with([' ', '.'])
                && !name
                    .chars()
                    .any(|c| c.is_control() || "<>:\"|?*".contains(c)),
            "invalid Windows workspace destination"
        );
    }
    Ok(result)
}

fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

fn safe_destination(p: &Project, r: &Record, path: &Path) -> Result<PathBuf> {
    let dest = candidate_path(path)?;
    registered_path(p, &r.name, &dest)?;
    for other in records(p)?.into_iter().filter(|other| other.id != r.id) {
        let other_target = match &other.transition {
            Some(Transition::Move { to }) => Some(to.as_path()),
            _ => None,
        };
        if other.holds_name() {
            ensure!(
                !overlaps(&dest, &other.path)
                    && !other_target.is_some_and(|to| overlaps(&dest, to)),
                "destination overlaps another managed workspace"
            );
        }
    }
    Ok(dest)
}

fn ensure_unoccupied(path: &Path) -> Result<()> {
    if exists(path)? {
        return Err(fault(
            "already_exists",
            "Workspace destination is occupied",
            json!({"path":path}),
        ));
    }
    Ok(())
}

/// The directory Graft keeps archives in, and sets aside what it deletes:
/// marked as the project's own, created when `create` says so.
pub(super) fn archives_dir(p: &Project, create: bool) -> Result<PathBuf> {
    let root = workspaces(p, false)?.join(ARCHIVES);
    marked_dir(&root, p.id(), create)?;
    Ok(root)
}

fn archive_path(p: &Project, r: &Record, create: bool) -> Result<PathBuf> {
    Ok(archives_dir(p, create)?.join(&r.id))
}

/// The name, in the archives directory, a discard sets graft `r` aside as.
fn discarding_name(r: &Record) -> String {
    format!("{DISCARDING}{}", r.id)
}

/// Where a discard sets the files of graft `r` aside before deleting them.
fn discard_path(p: &Project, r: &Record, create: bool) -> Result<PathBuf> {
    Ok(archives_dir(p, create)?.join(discarding_name(r)))
}

/// The archive path, checked against the one the record journaled.
fn recorded_archive(p: &Project, r: &Record) -> Result<PathBuf> {
    let archive = archive_path(p, r, false)?;
    ensure!(
        r.archive.as_ref() == Some(&archive),
        "invalid workspace archive path"
    );
    Ok(archive)
}

pub(super) fn sync_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Order the entries of the directory `path` before every later write
/// without flushing the device (see [`crate::registry::order`]). Creating a
/// graft orders its steps this way: the creation reports nothing until
/// [`finish`] durably writes the active record, which flushes them all.
pub(super) fn order_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    crate::registry::order(&File::open(path)?)?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Fully flush the device holding `path` if `other` is on another device.
/// Barriers order writes within one device only, so a creation step that
/// another device's next write depends on is flushed instead.
fn flush_if_elsewhere(path: &Path, other: &Path) -> Result<()> {
    if !file_id(path)?.same_volume(&file_id(other)?) {
        sync_directory(path)?;
    }
    Ok(())
}

/// Fully flush an unfinished reservation before a reply hands out its lease:
/// its steps were only ordered, and finish never flushed them.
pub(super) fn flush_reservation(p: &Project, r: &Record) -> Result<()> {
    sync_directory(&record_directory(p, false)?)?;
    match r.path.parent() {
        Some(parent) if exists(parent)? => sync_directory(parent),
        _ => Ok(()),
    }
}

fn same_filesystem(source: &Path, destination: &Path) -> Result<bool> {
    let parent = destination.parent().context("destination has no parent")?;
    Ok(file_id(source)?.same_volume(&file_id(parent)?))
}

/// Resume an exclusive rename using directory identity to distinguish the
/// operation's result from preexisting or replacement filesystem entries.
fn relocate(p: &Project, r: &Record, from: &Path, to: &Path, fresh_placement: bool) -> Result<()> {
    ensure!(from != to, "source and destination must differ");
    if exists(to)? {
        verify_checkout(p, r, to)
            .with_context(|| format!("destination {} is occupied", to.display()))?;
        ensure!(
            !exists(from)? || verify_endpoint(p, r, from).is_err(),
            "both relocation endpoints claim workspace ownership"
        );
    } else {
        candidate_path(to)?;
        verify_endpoint(p, r, from)?;
        if !fresh_placement {
            require_movable_git(r, from)?;
        }
        rename_exclusive(from, to).with_context(|| {
            format!("move workspace from {} to {}", from.display(), to.display())
        })?;
        if let Err(error) = verify_checkout(p, r, to) {
            rename_exclusive(to, from).context(
                "graft changed during rename and could not be returned to its original path",
            )?;
            return Err(error).context("graft changed during rename");
        }
    }
    // Persist the directory entries before committing the journal record.
    // A fresh placement only orders them, as the rest of the creation does.
    let from_parent = from.parent().context("source has no parent")?;
    let to_parent = to.parent().context("destination has no parent")?;
    let sync = if fresh_placement {
        order_directory
    } else {
        sync_directory
    };
    sync(to_parent)?;
    if from_parent != to_parent && exists(from_parent)? {
        sync(from_parent)?;
    }
    // An external Git command can run independently of our locks. If a
    // nested checkout appeared during the rename, retain both the data and
    // journal at the destination for recovery.
    if !fresh_placement {
        require_movable_git(r, to)?;
    }
    Ok(())
}

fn placement_source(root: &Path, r: &Record, from: &Path) -> Result<()> {
    ensure!(
        from.parent() == Some(root)
            && r.path == root.join(&r.name)
            && from
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(PENDING)),
        "invalid pending workspace location"
    );
    Ok(())
}

fn resume(p: &Project, r: &mut Record) -> Result<()> {
    ensure!(
        r.project == p.repo,
        "graft record belongs to a different primary"
    );
    registered_path(p, &r.name, &r.path)?;
    match r
        .transition
        .clone()
        .context("no workspace transition to resume")?
    {
        Transition::Place { from } => {
            let parent = workspaces(p, false)?;
            placement_source(&parent, r, &from)?;
            relocate(p, r, &from, &r.path, false)?;
        }
        Transition::Move { to } => {
            safe_destination(p, r, &to)?;
            relocate(p, r, &r.path, &to, false)?;
            r.path = to;
        }
        Transition::Retire { status, from } => {
            let archive = recorded_archive(p, r)?;
            if let Some(from) = &from {
                placement_source(&p.root, r, from)?;
            }
            relocate(p, r, from.as_deref().unwrap_or(&r.path), &archive, false)?;
            r.status = status;
            r.archived = Some(now());
            r.expiring = true;
        }
        Transition::Discard { status, seen } => {
            let retired = r.status.retired();
            let source = if retired {
                recorded_archive(p, r)?
            } else {
                registered_path(p, &r.name, &r.path)?;
                r.path.clone()
            };
            let aside = discard_path(p, r, false)?;
            // `relocate` verifies the graft at either end, finishes a rename
            // already made, and puts back a graft that changed meanwhile. A
            // directory that is not the graft's is never moved. With neither
            // end present, the files are already gone.
            if exists(&source)? || exists(&aside)? {
                relocate(p, r, &source, &aside, false)?;
            }
            // A process outside Graft's locks may have committed, moved a
            // ref or stashed after the caller judged the graft. If its state
            // is not what was judged, or cannot be read, it is put back and
            // archived instead.
            if let Some(seen) = &seen
                && exists(&aside)?
                && git_state(&aside).ok().as_ref() != Some(seen)
            {
                relocate(p, r, &aside, &r.path, false)?;
                let archive = archive_path(p, r, true)?;
                ensure_unoccupied(&archive)?;
                r.archive = Some(archive);
                r.head = None;
                r.transition = Some(Transition::Retire { status, from: None });
                persist(p, r)?;
                return resume(p, r);
            }
            // A deleted graft is rebuilt at the commit it was at: a merged
            // one at the merge's tip, an archive at its HEAD.
            if retired && r.head.is_none() {
                r.head = match &r.plan {
                    Some(plan) if status == Status::Landed => Some(plan.tip.clone()),
                    _ if exists(&aside)? => head_commit(&aside)?,
                    _ => None,
                };
            }
            r.status = status;
            r.archive = None;
            if !retired {
                r.archived = Some(now());
                r.expiring = true;
            }
        }
        Transition::Restore { lease, port } => {
            let archive = recorded_archive(p, r)?;
            safe_destination(p, r, &r.path)?;
            relocate(p, r, &archive, &r.path, false)?;
            r.previous.push(Retirement {
                lease: std::mem::replace(&mut r.lease, lease),
                status: r.status,
                path: r.path.clone(),
                plan: r.plan.take(),
                unmerged_head: r.unmerged_head.take(),
            });
            r.archive = None;
            r.archived = None;
            r.expiring = false;
            r.head = None;
            r.status = if r.initialized {
                Status::Active
            } else {
                Status::Pending
            };
            r.port = port;
            r.heartbeat = now();
        }
    }
    r.transition = None;
    persist(p, r)
}

fn port_for(registry: &Registry, name: &str) -> Result<u16> {
    let slots = u32::from(PORTS.end - PORTS.start);
    let hash = name
        .bytes()
        .fold(0u32, |a, b| a.wrapping_mul(31).wrapping_add(u32::from(b)));
    let used = registry
        .records
        .iter()
        .filter_map(|r| match r.transition {
            Some(Transition::Restore { port, .. }) => Some(port),
            _ if !r.status.retired() => Some(r.port),
            _ => None,
        })
        .chain(
            registry
                .damaged
                .iter()
                .flat_map(|d| d.ports.iter().copied()),
        )
        .collect::<HashSet<_>>();
    for offset in 0..slots {
        let port = PORTS.start + ((hash % slots + offset) % slots) as u16;
        if !used.contains(&port) {
            return Ok(port);
        }
    }
    bail!("all workspace port slots are in use")
}

const PORTS: std::ops::Range<u16> = 30000..50000;

fn valid_port(port: u16) -> bool {
    PORTS.contains(&port)
}

/// Reserve `name` for a new graft and hold its workspace lock, which the
/// caller keeps until the graft is built. Retrying `request_id` returns its
/// finished graft. An unfinished one is archived whole with a new lease, then
/// a fresh reservation takes the same name, path and request ID; see
/// [`archived_attempts`].
#[cfg(test)]
pub fn reserve(
    p: &Project,
    name: &str,
    request_id: Option<&str>,
    base: Option<&str>,
    branch: Option<&str>,
    request: Value,
) -> Result<Record> {
    reserve_locked(p, name, request_id, base, branch, request).map(|(r, _lock)| r)
}

/// Whether the live record `r` belongs to this request.
fn claims(
    r: &Record,
    requested: Option<&String>,
    base: Option<&str>,
    branch: Option<&str>,
    request: &Value,
) -> bool {
    requested.is_some_and(|lease| *lease == r.lease || r.superseded_by.as_ref() == Some(lease))
        && r.base.as_deref() == base
        && r.branch.as_deref() == branch
        && r.request == *request
        && !r.status.retired()
}

/// Give the unfinished attempt `r` a lease of its own, so the lease of its
/// request can name the graft a retry builds.
fn supersede(p: &Project, r: &mut Record) -> Result<()> {
    r.superseded_by = Some(std::mem::replace(&mut r.lease, Uuid::new_v4().to_string()));
    persist(p, r)
}

/// [`reserve`], returning the workspace lock the build must hold.
pub(super) fn reserve_locked(
    p: &Project,
    name: &str,
    request_id: Option<&str>,
    base: Option<&str>,
    branch: Option<&str>,
    request: Value,
) -> Result<(Record, WorkspaceLock)> {
    validate_name(name)?;
    if let Some(base) = base {
        git::checked_oid(base)?;
    }
    let requested = request_id
        .map(Uuid::parse_str)
        .transpose()?
        .map(|id| id.to_string());
    let in_use = || {
        fault(
            "already_exists",
            "Workspace name is already in use",
            json!({"name":name}),
        )
    };
    // A name held by another request is reported without waiting for its lock.
    let registry = scan(p)?;
    crate::trace::mark("reserve: read records");
    registry.damaged_name(name)?;
    let mine = match registry.current(name) {
        Some(r) if !claims(r, requested.as_ref(), base, branch, &request) => {
            return Err(in_use());
        }
        Some(_) => true,
        None => false,
    };
    if !exists(&p.state.join(NAMESPACE))? {
        validate_fresh_root(p)?;
    }
    crate::trace::mark("reserve: validate fresh root");
    let directory = record_directory(p, true)?;
    crate::trace::mark("reserve: record directory");
    let namespace = directory.parent().context("missing workspace namespace")?;
    let lock = match lock_in(namespace, name) {
        // Another add of this request holds it while building the graft.
        Err(error) if mine && is_busy(&error) => return Err(Building.into()),
        locked => locked?,
    };
    // Records for this name cannot change while the lock is held.
    let mut registry = scan(p)?;
    registry.damaged_name(name)?;
    if let Some(mut r) = registry.current(name).cloned() {
        if !claims(&r, requested.as_ref(), base, branch, &request) {
            return Err(in_use());
        }
        if requested.as_ref() == Some(&r.lease) {
            if r.placing() {
                resume(p, &mut r)?;
            }
            verify_current(p, &r)?;
            if r.status == Status::Active {
                return Ok((r, lock));
            }
            // An earlier attempt stopped before it finished.
            supersede(p, &mut r)?;
        }
        // Archive the whole attempt, so nothing it held is lost.
        if let Err(error) = begin_retirement(p, &mut r, Status::Dropped, None, Keep::Archive) {
            if held_open(&error) {
                return Err(fault(
                    "workspace_busy",
                    format!(
                        "A process still has files open in the interrupted attempt of graft {name}, so Graft could not archive it. Nothing was lost. Wait for that process to exit, or close it, then retry the same request"
                    ),
                    json!({"name":r.name,"path":r.path}),
                ));
            }
            // Best effort: the reply is still accurate if the flush fails.
            let _ = flush_reservation(p, &r);
            return Err(fault(
                "spawn_incomplete",
                format!("The interrupted attempt could not be archived: {error:#}"),
                json!({"name":r.name,"lease":r.lease,"path":r.path,"recovery":"Inspect the interrupted attempt at path. Run remove with --discard and this lease to archive it, then retry the request."}),
            ));
        }
        registry = scan(p)?;
    }
    let known = &registry.records;
    if let Some(lease) = &requested {
        let id = Uuid::parse_str(lease)?;
        if id.get_version() != Some(uuid::Version::Random)
            || id.get_variant() != uuid::Variant::RFC4122
        {
            return Err(fault(
                "invalid_request_id",
                "Use a randomly generated UUIDv4 for request_id",
                Value::Null,
            ));
        }
        ensure!(
            !known
                .iter()
                .any(|r| r.lease == *lease
                    || r.previous.iter().any(|old| old.lease == *lease)
                    // Another name's unfinished attempt was retried with it.
                    || (r.name != name && r.superseded_by.as_ref() == Some(lease))
                    || matches!(&r.transition, Some(Transition::Restore { lease: next, .. }) if next == lease))
                && !registry.damaged.iter().any(|d| d.leases.contains(lease)),
            "request_id has already been used"
        );
    }
    let root = workspaces(p, true)?;
    crate::trace::mark("reserve: workspace root");
    let path = root.join(name);
    ensure_unoccupied(&path)?;
    // Assemble the identity before exposing the workspace at its named path.
    let stage = private_stage(&root, PENDING)?;
    let admin = stage.path().join(".git");
    dir(&admin)?;
    let id = Uuid::new_v4().to_string();
    // Each step below is ordered before the next rather than flushed: a power
    // loss keeps a prefix of them, which recovery handles like an interrupted
    // reservation. The graft is reported only after finish flushes them all.
    crate::registry::atomic_ordered(
        &admin.join(MARKER),
        &serde_json::to_vec(&marker(p, &id, name))?,
    )?;
    // Hold the index lock from the start, so Git cannot write an index for
    // missing files at any point before the checkout is published.
    crate::storage::reserve_index(&admin)?;
    order_directory(&admin)?;
    order_directory(stage.path())?;
    order_directory(&root)?;
    crate::trace::mark("reserve: stage marker");
    let identity = Identity::read(stage.path())?;
    crate::trace::mark("reserve: identity");
    let port = port_for(&registry, name)?;
    let started = now();
    let from = stage.keep();
    let mut r = Record {
        id,
        name: name.into(),
        lease: requested.unwrap_or_else(|| Uuid::new_v4().to_string()),
        base: base.map(str::to_owned),
        branch: branch.map(str::to_owned),
        path,
        status: Status::Pending,
        plan: None,
        archive: None,
        locked: None,
        storage: Value::Null,
        request,
        port,
        created: started,
        heartbeat: started,
        project: p.repo.clone(),
        identity,
        initialized: false,
        transition: Some(Transition::Place { from: from.clone() }),
        previous: Vec::new(),
        unmerged_head: None,
        superseded_by: None,
        archived: None,
        expiring: false,
        head: None,
        rebuilt: None,
    };
    let result = (|| {
        // The stage precedes its record, the record the move, and the move
        // the cleared transition, also when the records are on another device.
        flush_if_elsewhere(&root, &directory)?;
        order_record(&directory, &r)?;
        crate::trace::mark("reserve: write placement");
        flush_if_elsewhere(&directory, &root)?;
        // The private stage was just created with only our marker and lock.
        relocate(p, &r, &from, &r.path, true)?;
        crate::trace::mark("reserve: relocate");
        flush_if_elsewhere(&root, &directory)?;
        r.transition = None;
        order_record(&directory, &r)
    })();
    if let Err(error) = result {
        // Best effort: the reply is still accurate if the flush fails.
        let _ = flush_reservation(p, &r);
        return Err(fault(
            "spawn_incomplete",
            format!("Workspace reservation could not be placed: {error:#}"),
            json!({"name":r.name,"lease":r.lease,"path":r.path}),
        ));
    }
    Ok((r, lock))
}

/// Whether `error` is Windows refusing to move a directory because a process
/// still has a file, or its working directory, open inside it. Retrying once
/// that process exits succeeds.
fn held_open(error: &anyhow::Error) -> bool {
    cfg!(windows)
        && error
            .chain()
            .filter_map(|cause| cause.downcast_ref::<io::Error>())
            .any(|cause| matches!(cause.raw_os_error(), Some(5 | 32)))
}

/// The record a retry of `request_id` concerns: the live graft holding that
/// lease, or the unfinished attempt it replaced, so the retry reuses the
/// options and base that attempt reserved.
pub fn for_request(p: &Project, name: &str, request_id: &str) -> Option<Record> {
    let registry = scan(p).ok()?;
    if registry.damaged_name(name).is_err() {
        return None;
    }
    registry
        .records
        .iter()
        .filter(|r| r.name == name)
        .find(|r| r.lease == request_id && !r.status.retired())
        .or_else(|| {
            registry
                .records
                .iter()
                .rev()
                .find(|r| r.name == name && r.superseded_by.as_deref() == Some(request_id))
        })
        .cloned()
}

/// Archives of unfinished attempts that a retry of `r`'s request replaced,
/// each with its archive path and its own lease. The request's lease is `r`'s
/// lease, one of its earlier leases once `r` was restored, or a lease of the
/// deleted graft `r` was rebuilt from, so every reply about the graft names
/// them, even after the add reply was lost.
fn attempts_of(records: &[Record], r: &Record) -> Vec<Value> {
    fn leases_of(r: &Record) -> impl Iterator<Item = &str> {
        std::iter::once(r.lease.as_str()).chain(r.previous.iter().map(|old| old.lease.as_str()))
    }
    let mut leases: Vec<&str> = leases_of(r).collect();
    let mut next = 0;
    while let Some(&lease) = leases.get(next) {
        next += 1;
        for from in records
            .iter()
            .filter(|a| a.name == r.name && a.rebuilt.as_deref() == Some(lease))
        {
            for old in leases_of(from) {
                if !leases.contains(&old) {
                    leases.push(old);
                }
            }
        }
    }
    records
        .iter()
        .filter(|a| {
            a.name == r.name
                && a.status.retired()
                && a.superseded_by
                    .as_deref()
                    .is_some_and(|lease| leases.contains(&lease))
        })
        .map(|a| json!({"archive_path": a.archive, "lease": a.lease}))
        .collect()
}

/// [`attempts_of`] the graft `r`, read from the current records.
pub fn archived_attempts(p: &Project, r: &Record) -> Result<Vec<Value>> {
    Ok(attempts_of(&scan(p)?.records, r))
}

pub fn finish(p: &Project, r: &mut Record) -> Result<()> {
    let directory = record_directory(p, false)?;
    let mut live = matching_record(&directory, r)?;
    ensure!(
        live.project == p.repo && live.status == Status::Pending && live.transition.is_none(),
        "graft is not pending or placement requires recovery"
    );
    registered_path(p, &live.name, &live.path)?;
    let detached = verify_at(
        &live.path,
        &live.identity,
        &marker(p, &live.id, &live.name),
        true,
    )?;
    verify_git_location(&live.path, detached)?;
    // The record's durable write below flushes only its own device.
    flush_if_elsewhere(&live.path.join(".git"), &directory)?;
    live.initialized = true;
    live.status = Status::Active;
    live.heartbeat = now();
    live.storage.clone_from(&r.storage);
    live.locked.clone_from(&r.locked);
    write_record(&directory, &live)?;
    *r = live;
    Ok(())
}

fn require_unlocked(r: &Record) -> Result<()> {
    if r.locked.is_some() {
        return Err(fault(
            "workspace_locked",
            "The workspace is locked",
            json!({"name":r.name}),
        ));
    }
    Ok(())
}

pub fn move_workspace(p: &Project, name: &str, lease: &str, path: &Path) -> Result<Record> {
    let mut r = authenticate(p, name, lease)?;
    let _lock = workspace_lock(p, name)?;
    require_unlocked(&r)?;
    ensure!(r.plan.is_none(), "graft has a merge in progress");
    let to = safe_destination(p, &r, path)?;
    if let Some(Transition::Move { to: pending }) = &r.transition {
        ensure!(*pending == to, "graft already has a move in progress");
    } else {
        verify(p, &r)?;
        if r.path == to {
            return Ok(r);
        }
        require_movable_git(&r, &r.path)?;
        ensure!(
            !overlaps(&r.path, &to),
            "destination overlaps the workspace"
        );
        ensure_unoccupied(&to)?;
        ensure!(
            same_filesystem(&r.path, &to)?,
            "graft moves must stay on the same filesystem"
        );
        r.transition = Some(Transition::Move { to });
        persist(p, &r)?;
    }
    resume(p, &mut r)?;
    Ok(r)
}

pub fn repair(p: &Project, name: &str, lease: &str, path: &Path) -> Result<Record> {
    let mut r = authenticate(p, name, lease)?;
    let _lock = workspace_lock(p, name)?;
    let path = safe_destination(p, &r, path)?;
    verify_checkout(p, &r, &path)?;
    require_movable_git(&r, &path)?;
    match &r.transition {
        Some(Transition::Move { to }) if *to == path => resume(p, &mut r)?,
        None | Some(Transition::Move { .. }) => {
            ensure!(
                r.path == path || !exists(&r.path)? || verify_endpoint(p, &r, &r.path).is_err(),
                "the workspace still exists at its registered path"
            );
            r.path = path;
            r.transition = None;
            persist(p, &r)?;
        }
        Some(_) => bail!("graft has a lifecycle transition in progress"),
    }
    Ok(r)
}

pub fn lock(p: &Project, name: &str, lease: &str, reason: Option<&str>) -> Result<Record> {
    let mut r = authenticate(p, name, lease)?;
    let _lock = workspace_lock(p, name)?;
    verify(p, &r)?;
    ensure!(r.plan.is_none(), "graft has a merge in progress");
    r.locked = Some(reason.unwrap_or_default().into());
    persist(p, &r)?;
    Ok(r)
}

pub fn unlock(p: &Project, name: &str, lease: &str) -> Result<Record> {
    let mut r = authenticate(p, name, lease)?;
    let _lock = workspace_lock(p, name)?;
    verify(p, &r)?;
    r.locked = None;
    persist(p, &r)?;
    Ok(r)
}

/// Archive the graft `r`, or with [`Keep::Nothing`] delete its files, as
/// `status`. A retirement already journaled is finished whatever `keep`
/// says. A graft whose creation never finished is always archived.
fn begin_retirement(
    p: &Project,
    r: &mut Record,
    status: Status,
    unmerged_head: Option<&str>,
    keep: Keep,
) -> Result<()> {
    require_unlocked(r)?;
    ensure!(
        (status == Status::Landed) == r.plan.is_some(),
        "retirement does not match the workspace merge plan"
    );
    match &r.transition {
        Some(
            Transition::Retire {
                status: pending, ..
            }
            | Transition::Discard {
                status: pending, ..
            },
        ) => {
            ensure!(
                *pending == status,
                "graft already has a retirement in progress"
            );
        }
        None if matches!(keep, Keep::Nothing { .. }) && r.status == Status::Active => {
            let Keep::Nothing { seen } = keep else {
                unreachable!()
            };
            verify_current(p, r)?;
            require_movable_git(r, &r.path)?;
            let aside = discard_path(p, r, true)?;
            ensure_unoccupied(&aside)?;
            ensure!(
                same_filesystem(&r.path, &aside)?,
                "archives must be on the same filesystem as the workspace"
            );
            r.head = head_commit(&r.path)?;
            r.unmerged_head = unmerged_head.map(str::to_owned);
            r.transition = Some(Transition::Discard {
                status,
                seen: Some(seen),
            });
            persist(p, r)?;
        }
        _ => {
            let (archive, from) = retirement_destination(p, r)?;
            r.archive = Some(archive);
            r.unmerged_head = unmerged_head.map(str::to_owned);
            r.transition = Some(Transition::Retire { status, from });
            persist(p, r)?;
        }
    }
    resume(p, r)
}

/// Check before applying mutations to the primary that the graft can be
/// both archived and deleted, as which it is retired depends on what it
/// still holds afterwards. A merge already interrupted during its archive
/// move or deletion can proceed directly to replay.
pub fn preflight_retire(p: &Project, r: &Record) -> Result<()> {
    if r.retiring_to().is_none() {
        retirement_destination(p, r)?;
        if r.transition.is_none() && r.status == Status::Active {
            // On the archives' filesystem, which the archive check verified.
            ensure_unoccupied(&discard_path(p, r, true)?)?;
        }
    }
    Ok(())
}

pub(super) fn has_linked_checkouts(path: &Path) -> Result<bool> {
    let linked = path.join(".git").join("worktrees");
    if exists(&linked)? {
        owned_directory(&linked)?;
        return Ok(fs::read_dir(linked)?.next().transpose()?.is_some());
    }
    Ok(false)
}

fn require_movable_git(r: &Record, path: &Path) -> Result<()> {
    check_relocation_tree(path)?;
    ensure!(
        !has_linked_checkouts(path)?,
        "graft has external Git linked checkouts"
    );
    if r.initialized {
        // A configured worktree path can change meaning after an otherwise
        // successful directory rename. Preserve that configuration in place.
        ensure_relocatable_worktree(path)?;
    }
    Ok(())
}

fn ensure_relocatable_worktree(path: &Path) -> Result<()> {
    let config = git::raw(path, &["config", "--get", "core.worktree"])?;
    ensure!(
        config.status.code() == Some(1)
            || (config.status.success()
                && std::str::from_utf8(&config.stdout).is_ok_and(|value| Path::new(
                    value.trim_end_matches(['\r', '\n'])
                ) == Path::new(".."))),
        "graft has a configured or unverified Git working directory"
    );
    Ok(())
}

fn retirement_destination(p: &Project, r: &Record) -> Result<(PathBuf, Option<PathBuf>)> {
    let from = if let Some(Transition::Place { from }) = &r.transition {
        let root = workspaces(p, false)?;
        placement_source(&root, r, from)?;
        // The rename may already have completed while the record still says
        // Place. If a foreign path won the destination, keep that path intact.
        if verify_endpoint(p, r, &r.path).is_ok() {
            None
        } else {
            verify_endpoint(p, r, from)?;
            Some(from.clone())
        }
    } else {
        verify_current(p, r)?;
        None
    };
    require_unlocked(r)?;
    let source = from.as_deref().unwrap_or(&r.path);
    require_movable_git(r, source)?;
    let archive = archive_path(p, r, true)?;
    ensure_unoccupied(&archive)?;
    ensure!(
        same_filesystem(source, &archive)?,
        "archives must be on the same filesystem as the workspace"
    );
    Ok((archive, from))
}

/// The Git state of the graft at `path` that a commit, a new branch or tag,
/// a stash or a checkout changes: the branch HEAD names, the commit it is
/// at, every ref with its target, and every edited or untracked file that
/// is not ignored.
pub(super) fn git_state(path: &Path) -> Result<String> {
    let edits: Vec<(String, Vec<u8>)> = git::edits(path)?
        .into_iter()
        .map(|change| (change.status, change.name))
        .collect();
    Ok(format!(
        "{:?} {:?}\n{}\n{edits:?}",
        git::symbolic_ref(path, "HEAD")?,
        head_commit(path)?,
        git::text(path, &["for-each-ref", "--format=%(objectname) %(refname)"])?
    ))
}

/// The commit HEAD names in the graft at `path`, or None while its branch
/// is unborn.
fn head_commit(path: &Path) -> Result<Option<String>> {
    if let Some(branch) = git::symbolic_ref(path, "HEAD")? {
        let found = git::raw(path, &["show-ref", "--verify", "--quiet", &branch])?;
        match found.status.code() {
            Some(0) => {}
            Some(1) => return Ok(None),
            _ => bail!("could not verify the graft's HEAD"),
        }
    }
    git::oid(path, "HEAD").map(Some)
}

/// Archive the graft `name`, or with [`Keep::Nothing`] delete its files
/// and keep only its record, as `status`. A pending archive or deletion is
/// finished whatever `keep` says. The caller holds the workspace lock until
/// the Git operation and this transition have both completed.
/// `unmerged_head` is journaled with a new retirement only; a replay keeps
/// what the first attempt recorded.
pub fn retire(
    p: &Project,
    name: &str,
    lease: &str,
    status: Status,
    unmerged_head: Option<&str>,
    keep: Keep,
) -> Result<Record> {
    ensure!(status.retired(), "expected terminal workspace status");
    if let Ok(mut completed) = load_retired(p, name, lease) {
        ensure!(
            completed.status == status,
            "graft was retired by another operation"
        );
        // An interrupted deletion of the graft's archive is finished.
        if matches!(completed.transition, Some(Transition::Discard { .. })) {
            resume(p, &mut completed)?;
        }
        return Ok(completed);
    }
    let mut r = authenticate(p, name, lease)?;
    begin_retirement(p, &mut r, status, unmerged_head, keep)?;
    Ok(r)
}

#[cfg(test)]
pub fn restore(p: &Project, name: &str, lease: &str) -> Result<Record> {
    match restore_locked(p, name, lease, || Ok(()))? {
        Reopen::Archive(r, _) | Reopen::Rebuild(r) => Ok(r),
    }
}

/// What a restore reopens the graft from.
pub(super) enum Reopen {
    /// Its archive was moved back. When this call reopened it, the graft's
    /// lock comes back still held, so the caller can go on working in the
    /// graft before any other command. A repeat of a finished restore
    /// returns the graft as it is, without the lock.
    Archive(Record, Option<WorkspaceLock>),
    /// Its files were deleted. The record names, in `rebuilt`, the request
    /// that builds it again through `add`, so a retry returns the same graft.
    Rebuild(Record),
}

/// Reopen the archived or deleted graft `name`. `before_reopen` runs before
/// an archive is moved back or a pending move finished, so the caller can
/// refuse first; it is not called for a rebuild, which `add` checks itself.
pub(super) fn restore_locked(
    p: &Project,
    name: &str,
    lease: &str,
    before_reopen: impl FnOnce() -> Result<()>,
) -> Result<Reopen> {
    validate_name(name)?;
    let registry = scan(p)?;
    registry.damaged_name(name)?;
    let known = &registry.records;
    let active = current(known, name);
    if let Some(r) = active
        && !r.status.retired()
        && r.previous.last().is_some_and(|old| old.lease == lease)
    {
        let _lock = workspace_lock(p, name)?;
        verify(p, r)?;
        return Ok(Reopen::Archive(r.clone(), None));
    }
    let mut r = known
        .iter()
        .find(|r| r.name == name && r.lease == lease && r.status.retired())
        .cloned()
        .ok_or_else(|| registry.missing(name, bad_lease(name)))?;
    if r.transition.is_none() && !r.initialized {
        return Err(unfinished_creation(&r));
    }
    let lock = workspace_lock(p, name)?;
    // An interrupted deletion of the archive is finished first: an archive
    // being deleted is never restored, however far the deletion got.
    if matches!(r.transition, Some(Transition::Discard { .. })) {
        resume(p, &mut r)?;
    }
    let deleted = r.archive.is_none() && r.transition.is_none();
    // The graft an earlier restore rebuilt, or its unfinished attempt, holds
    // the name; `add` returns it or finishes it.
    if let Some(active) = active
        && active.id != r.id
        && !(deleted && rebuild_attempt(&r, active))
    {
        let what = if deleted {
            "rebuilding it"
        } else {
            "restoring the archive"
        };
        return Err(fault(
            "already_exists",
            format!("Another graft is using this name; merge or remove it before {what}"),
            json!({"name": name, "archive_path": r.archive}),
        ));
    }
    if deleted {
        rebuildable(p, &r, rebuilt_state(known, &r))?;
        // A request `add` cannot read refuses before anything is recorded.
        recorded_request(&r)?;
        if r.rebuilt.is_none() {
            r.rebuilt = Some(Uuid::new_v4().to_string());
            persist(p, &r)?;
        }
        return Ok(Reopen::Rebuild(r));
    }
    before_reopen()?;
    if r.transition.is_none() {
        // A missing or hand-edited archive is left exactly as found.
        let archive = recorded_archive(p, &r)
            .and_then(|archive| verify_checkout(p, &r, &archive).map(|()| archive))
            .map_err(|error| {
                fault(
                    "archive_damaged",
                    format!(
                        "The graft archive is missing or damaged, so restore left it untouched: {error:#}"
                    ),
                    json!({"name": name, "archive_path": r.archive}),
                )
            })?;
        require_movable_git(&r, &archive)?;
        safe_destination(p, &r, &r.path)?;
        ensure_unoccupied(&r.path)?;
        ensure!(
            same_filesystem(&archive, &r.path)?,
            "graft restores must stay on the same filesystem"
        );
        r.transition = Some(Transition::Restore {
            lease: Uuid::new_v4().to_string(),
            port: port_for(&registry, name)?,
        });
        persist(p, &r)?;
    }
    resume(p, &mut r)?;
    Ok(Reopen::Archive(r, Some(lock)))
}

/// What became of the graft a restore rebuilt from the deleted record `r`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rebuilt {
    /// Not rebuilt, or the rebuild did not finish: a restore builds it.
    Open,
    /// The rebuilt graft is live; a restore returns it.
    Live,
    /// The rebuilt graft was merged, removed or restored since.
    Consumed,
}

fn rebuilt_state(known: &[Record], r: &Record) -> Rebuilt {
    let Some(lease) = &r.rebuilt else {
        return Rebuilt::Open;
    };
    let mut state = Rebuilt::Open;
    for other in known.iter().filter(|other| other.id != r.id) {
        if (other.lease == *lease && other.status.retired())
            || other.previous.iter().any(|old| old.lease == *lease)
        {
            return Rebuilt::Consumed;
        }
        if other.lease == *lease && other.status == Status::Active {
            state = Rebuilt::Live;
        }
    }
    state
}

/// Whether `other` is the graft, or an unfinished attempt at it, that a
/// restore of the deleted record `r` is building. A retry of an attempt
/// moves the request's lease to `superseded_by`.
fn rebuild_attempt(r: &Record, other: &Record) -> bool {
    r.rebuilt
        .as_ref()
        .is_some_and(|lease| other.lease == *lease || other.superseded_by.as_ref() == Some(lease))
}

/// The `add` request the deleted graft `r` was created with, without the
/// project history it recorded.
pub(super) fn recorded_request(r: &Record) -> Result<crate::api::Spawn> {
    let mut request = r.request.clone();
    let fields = request
        .as_object_mut()
        .context("the graft's add request was not recorded")?;
    fields.remove("project_local_history");
    fields.remove("project_history");
    serde_json::from_value(request).context("read the graft's recorded add request")
}

/// Refuse to rebuild the deleted graft `r` when the graft an earlier
/// restore rebuilt was retired since, or when the commit it was deleted at
/// is gone. The record is left as it is.
fn rebuildable(p: &Project, r: &Record, rebuilt: Rebuilt) -> Result<()> {
    match rebuilt {
        // `add` returns the rebuilt graft without building anything.
        Rebuilt::Live => return Ok(()),
        Rebuilt::Consumed => {
            return Err(fault(
                "already_restored",
                format!(
                    "Graft {} was already restored, and that graft has since been merged, removed or restored; use the lease its last command returned",
                    r.name
                ),
                json!({"name": r.name}),
            ));
        }
        Rebuilt::Open => {}
    }
    let Some(oid) = rebuild_base(r) else {
        return if r.request["orphan"].is_string() {
            Ok(())
        } else {
            Err(fault(
                "restore_unavailable",
                format!(
                    "Graft {} had no commit when its files were deleted, so it cannot be rebuilt",
                    r.name
                ),
                json!({"name": r.name, "head": r.head}),
            ))
        };
    };
    // A merged graft's tip stays pinned in the private merge store, which
    // `restore` copies it from when the primary no longer has it.
    let pinned = || match (&r.plan, r.status) {
        (Some(plan), Status::Landed) => super::land::has_tip(p, plan),
        _ => false,
    };
    if !in_primary(p, oid)? && !pinned() {
        return Err(fault(
            "restore_unavailable",
            format!(
                "The commit graft {} was deleted at, {oid}, is no longer in the primary, so it cannot be rebuilt",
                r.name
            ),
            json!({"name": r.name, "head": oid}),
        ));
    }
    Ok(())
}

/// Whether the primary has the commit `oid`, reachable or not.
pub(super) fn in_primary(p: &Project, oid: &str) -> Result<bool> {
    let found = git::raw(&p.repo, &["cat-file", "-e", &format!("{oid}^{{commit}}")])?;
    Ok(found.status.success())
}

/// The commit a deleted graft is rebuilt at: the merge's tip for a merged
/// graft, otherwise its HEAD when its files were deleted. None for a graft
/// whose branch was unborn.
pub(super) fn rebuild_base(r: &Record) -> Option<&str> {
    match (&r.plan, r.status) {
        (Some(plan), Status::Landed) => Some(&plan.tip),
        _ => r.head.as_deref(),
    }
}

/// Whether any graft may still be live. A damaged record counts as live:
/// its state is unknown, so caches it might use must be kept.
pub fn has_live(p: &Project) -> Result<bool> {
    let registry = scan(p)?;
    Ok(!registry.damaged.is_empty()
        || registry
            .records
            .iter()
            .any(|r| !r.status.retired() || r.transition.is_some()))
}

/// The commits the grafts that are not archived were created at, or None
/// when a record is damaged, since its graft's base cannot be told.
pub fn live_bases(p: &Project) -> Result<Option<HashSet<String>>> {
    let registry = scan(p)?;
    if !registry.damaged.is_empty() {
        return Ok(None);
    }
    Ok(Some(
        registry
            .records
            .iter()
            .filter(|r| !r.status.retired() || r.transition.is_some())
            .filter_map(|r| r.base.clone())
            .collect(),
    ))
}

/// The IDs of the grafts that are not archived. A damaged record counts, as
/// in [`has_live`]: its graft may still be active.
pub fn live_ids(p: &Project) -> Result<HashSet<String>> {
    let registry = scan(p)?;
    let live = registry.records.iter().filter(|r| !r.status.retired());
    let damaged = registry
        .damaged
        .iter()
        .filter_map(|d| Some(d.file.file_stem()?.to_str()?.to_owned()));
    Ok(live.map(|r| r.id.clone()).chain(damaged).collect())
}

pub fn list(p: &Project) -> Result<Vec<Summary>> {
    Ok(records(p)?
        .into_iter()
        .filter(|r| !r.status.retired() || r.transition.is_some())
        .map(|r| {
            let available = registered_path(p, &r.name, &r.path).is_ok()
                && verify_endpoint(p, &r, &r.path).is_ok();
            summary(&r, available, None)
        })
        .collect())
}

pub fn recoverable(p: &Project) -> Result<Vec<Summary>> {
    let mut result = Vec::new();
    let known = records(p)?;
    let states: Vec<Rebuilt> = known.iter().map(|r| rebuilt_state(&known, r)).collect();
    for (mut r, rebuilt) in known.into_iter().zip(states) {
        if r.status.retired() {
            let (available, restore) = match &r.archive {
                Some(path) => (
                    !matches!(r.transition, Some(Transition::Discard { .. }))
                        && archive_path(p, &r, false).is_ok_and(|expected| expected == *path)
                        && verify_endpoint(p, &r, path).is_ok(),
                    "archive",
                ),
                // A deleted graft is rebuilt from the commit it was at, or
                // as an empty orphan branch, until a rebuild finishes.
                None => (
                    rebuilt == Rebuilt::Open
                        && (r.head.is_some() || r.request["orphan"].is_string()),
                    "rebuild",
                ),
            };
            result.push(Summary {
                restore: available.then_some(restore),
                ..summary(&r, available, None)
            });
        }
        r.archive = None;
        r.transition = None;
        for (index, old) in std::mem::take(&mut r.previous).into_iter().enumerate() {
            r.lease = old.lease;
            r.path = old.path;
            r.status = old.status;
            r.plan = old.plan;
            r.unmerged_head = old.unmerged_head;
            let mut prior = summary(&r, false, Some("restored"));
            prior.receipt_id = Some(format!("{}:{}", r.id, index + 1));
            result.push(prior);
        }
    }
    Ok(result)
}

/// Why an expired graft is kept, or None when nothing in it exists anywhere
/// else, judged from its files and refs; and whether its disposable ignored
/// files may be slimmed away meanwhile. Ignored files never keep a graft.
/// An operation in progress, or a file whose edits Git status hides, keeps
/// it as `dirty`, untouched.
fn prune_eligibility(
    p: &Project,
    r: &Record,
    detached: Option<usize>,
) -> Result<(Option<&'static str>, bool)> {
    let path = &r.path;
    if let Err(error) = check_relocation_tree(path) {
        return if is_nested_git_error(&error) {
            Ok((Some("nested_git_metadata"), false))
        } else {
            Err(error)
        };
    }
    verify_git_location(path, detached)?;
    if has_linked_checkouts(path)? {
        return Ok((Some("linked_checkouts"), false));
    }
    ensure_relocatable_worktree(path)?;
    if git::check_idle(path).is_err() {
        return Ok((Some("dirty"), false));
    }
    let found = super::space::unique_work(r, path, &p.repo, None)?;
    let reason = [
        "nested_git_metadata",
        "linked_checkouts",
        "dirty",
        "changed",
    ]
    .into_iter()
    .find(|reason| found.iter().any(|found| found.reason == *reason));
    Ok((reason, matches!(reason, Some("dirty" | "changed"))))
}

/// Whether the only thing keeping an expired graft from being deleted could
/// be the `pre-archive` hook's to remove: untracked files, with no operation
/// in progress, no change to a tracked file and no ref no primary branch
/// contains.
fn hook_may_clear(p: &Project, r: &Record) -> Result<bool> {
    Ok(git::check_idle(&r.path).is_ok()
        && git::changes(&r.path)?
            .iter()
            .all(|change| change.status == "??" || change.status == "!!")
        && unmerged_refs_at(r, &r.path)?.iter().all(|(_, oid)| {
            oid.as_deref()
                .is_some_and(|oid| in_primary_branches(&p.repo, oid))
        }))
}

/// Every way the graft's refs differ from how it was created: commits on its
/// branch or a moved HEAD, other branches, tags, a stash or any other ref.
/// Each is work that a merge never took, described for the person. New
/// commits on the graft's own branch or detached HEAD also carry their tip,
/// since another route (Git, another graft) may already have merged them;
/// a stash, a tag or another branch is always the person's to keep. The
/// graft's files are at `path`: its own path, or where they were moved to.
pub(super) fn unmerged_refs_at(r: &Record, path: &Path) -> Result<Vec<(String, Option<String>)>> {
    let expected = r
        .branch
        .as_ref()
        .map(|branch| format!("refs/heads/{branch}"));
    let mut found = Vec::new();
    let head = git::symbolic_ref(path, "HEAD")?;
    if head != expected {
        found.push((
            match &head {
                Some(other) => format!("HEAD is on {other}"),
                None => "HEAD is detached".to_owned(),
            },
            None,
        ));
    }
    let refs = git::text(path, &["for-each-ref", "--format=%(refname) %(objectname)"])?;
    let mut has_branch = false;
    for line in refs.lines() {
        let (name, oid) = line.split_once(' ').context("malformed Git ref listing")?;
        if Some(name) == expected.as_deref() {
            has_branch = true;
            if r.base.as_deref() != Some(oid) {
                let commits = format!("commits on branch {}", short_ref(name));
                found.push((commits, Some(oid.to_owned())));
            }
        } else if name == "refs/stash" {
            found.push(("a stash".to_owned(), None));
        } else if let Some(tag) = name.strip_prefix("refs/tags/") {
            found.push((format!("tag {tag}"), None));
        } else if let Some(branch) = name.strip_prefix("refs/heads/") {
            found.push((format!("branch {branch}"), None));
        } else {
            found.push((format!("ref {name}"), None));
        }
    }
    match (&expected, &r.base) {
        (Some(branch), Some(_)) if !has_branch => {
            found.push((format!("branch {} was deleted", short_ref(branch)), None));
        }
        _ => {}
    }
    if let Some(base) = &r.base
        && head.is_none()
    {
        let tip = git::oid(path, "HEAD")?;
        if tip != *base {
            found.push(("commits on the detached HEAD".to_owned(), Some(tip)));
        }
    }
    Ok(found)
}

/// Whether `oid` is a commit already reachable from a local branch of the
/// primary checkout, so its history is kept there even if this graft goes.
/// A commit the primary does not have, or any error, counts as not merged.
pub(super) fn in_primary_branches(primary: &Path, oid: &str) -> bool {
    git::text(
        primary,
        &[
            "for-each-ref",
            "--count=1",
            "--format=%(refname)",
            "--contains",
            oid,
            "refs/heads",
        ],
    )
    .is_ok_and(|branch| !branch.trim().is_empty())
}

fn short_ref(name: &str) -> &str {
    name.strip_prefix("refs/heads/").unwrap_or(name)
}

/// `remove` without `--discard` archives only a graft whose refs are as
/// they were created, or whose new commits a branch of the primary already
/// contains (merged through Git or another graft). A stash, a deleted branch
/// or a moved HEAD always counts. Otherwise it names the work it found.
pub fn require_merged(r: &Record, primary: &Path) -> Result<()> {
    let found: Vec<String> = unmerged_refs_at(r, &r.path)?
        .into_iter()
        .filter(|(_, oid)| {
            !oid.as_deref()
                .is_some_and(|oid| in_primary_branches(primary, oid))
        })
        .map(|(description, _)| description)
        .collect();
    if found.is_empty() {
        return Ok(());
    }
    Err(fault(
        "unmerged_work",
        format!(
            "Graft {} has work that is not merged: {}. Merge it, or archive it with --discard and keep the recovery lease",
            r.name,
            found.join(", ")
        ),
        json!({"name":r.name,"found":found}),
    ))
}

pub(super) fn is_nested_git_error(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<crate::api::Fault>()
        .is_some_and(|fault| fault.code == "nested_git_metadata")
}

fn open_existing_lock(p: &Project, name: &str) -> Result<WorkspaceLock> {
    let path = state_dir(p, false)?.join("locks");
    owned_directory(&path)?;
    let lock = path.join(name);
    let metadata = fs::symlink_metadata(&lock)?;
    ensure!(
        metadata.is_file() && !is_reparse_point(&metadata),
        "graft lock is not an ordinary file"
    );
    try_lock(open_exclusive(&lock, name)?, name)
}

/// What prune calls while it goes through the expired grafts.
pub(super) trait PruneHost {
    /// Before prune deletes a graft: run the project's `pre-archive` hooks
    /// for the graft and return their reports, none when no hook is
    /// configured, each `skipped` when the caller may not run hooks. It may
    /// release the project lock while the hooks run, and holds it again when
    /// it returns.
    fn pre_archive(&mut self, r: &Record) -> Result<Vec<Value>>;

    /// After each graft: returns whether the project lock was released
    /// meanwhile, so prune reads the records again.
    fn between(&mut self) -> Result<bool>;
}

/// A test's prune host: a closure as the `pre-archive` hook, and the project
/// lock held throughout.
#[cfg(test)]
impl<F: FnMut(&Record) -> Result<Vec<Value>>> PruneHost for F {
    fn pre_archive(&mut self, r: &Record) -> Result<Vec<Value>> {
        self(r)
    }

    fn between(&mut self) -> Result<bool> {
        Ok(false)
    }
}

/// The file whose presence says the archives a project had before Graft
/// deleted merged grafts were checked, by [`delete_merged_archives`].
const ARCHIVES_CHECKED: &str = "archives-checked";
/// The landed archives [`delete_merged_archives`] decided to keep before it
/// could finish, so it neither checks nor reports them again.
const ARCHIVES_KEPT: &str = "archives-kept";

/// Delete, once per project, the archives merges made before Graft deleted
/// merged grafts, where nothing in them exists anywhere else: each landed
/// graft's archive with no `unmerged_head`, judged with the merge's tip as
/// merged. Its record stays, with its archive time, so it still expires and
/// can be rebuilt meanwhile. An archive that holds work is kept, and so is
/// one that cannot be checked, such as one cut short: Graft never deletes
/// what it cannot judge. Both are decided. One already gone has nothing left
/// to delete. An archive whose graft is busy, or whose deletion cannot start
/// or finish, is kept undecided, reported with an `error`, and the pass
/// runs again next time without checking or reporting again the archives it
/// kept; once every archive is decided it never runs again. A deletion an
/// earlier pass left journaled is finished. Without a graft root nothing can
/// be checked, so nothing is decided. A preview, without `apply`, changes
/// nothing and reports what `apply` would. Returns `{name, id, path}` for
/// each archive deleted, with `kept` (`unmerged_work` or `unreadable`) for
/// each kept, and `error` for each that could not be checked or decided.
pub(super) fn delete_merged_archives(p: &Project, apply: bool) -> Result<Vec<Value>> {
    let marker = p.state.join(ARCHIVES_CHECKED);
    if exists(&marker)? || !exists(&p.root)? {
        return Ok(Vec::new());
    }
    let progress = p.state.join(ARCHIVES_KEPT);
    // A list that cannot be read only means checking those archives again.
    let mut kept: Vec<String> = fs::read(&progress)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let mut report = Vec::new();
    let mut decided = true;
    if owned_archives(p)?.is_some() {
        for mut r in records(p)? {
            let journaled = match &r.transition {
                None => false,
                Some(Transition::Discard {
                    status: Status::Landed,
                    ..
                }) => true,
                Some(_) => continue,
            };
            if r.status != Status::Landed
                || r.archive.is_none()
                || r.plan.is_none()
                || kept.contains(&r.id)
            {
                continue;
            }
            let mut entry = json!({"name": r.name, "id": r.id, "path": r.archive});
            let verdict = if r.unmerged_head.is_some() {
                Ok(Verdict::Keep("unmerged_work", None))
            } else {
                // A preview creates no lock file: with none, nobody holds it.
                let lock = if apply {
                    workspace_lock(p, &r.name).map(Some)
                } else if exists(&state_dir(p, false)?.join("locks").join(&r.name))? {
                    open_existing_lock(p, &r.name).map(Some)
                } else {
                    Ok(None)
                };
                lock.and_then(|_lock| {
                    let verdict = if journaled {
                        Verdict::Delete
                    } else {
                        judge_merged_archive(p, &r)
                    };
                    if apply && verdict == Verdict::Delete {
                        discard_merged_archive(p, &mut r, journaled)?;
                    }
                    Ok(verdict)
                })
            };
            match verdict {
                Ok(Verdict::Delete) => report.push(entry),
                Ok(Verdict::Gone) => {}
                Ok(Verdict::Keep(why, error)) => {
                    entry["kept"] = json!(why);
                    if let Some(error) = error {
                        entry["error"] = json!(error);
                    }
                    report.push(entry);
                    kept.push(r.id.clone());
                }
                Err(error) => {
                    decided = false;
                    entry["error"] = json!(format!("{error:#}"));
                    report.push(entry);
                }
            }
        }
    }
    if apply {
        if decided {
            crate::registry::atomic(&marker, now().to_string().as_bytes())?;
            match fs::remove_file(&progress) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
                _ => {}
            }
        } else {
            crate::registry::atomic(&progress, &serde_json::to_vec(&kept)?)?;
        }
    }
    Ok(report)
}

/// What [`delete_merged_archives`] does with one landed archive.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    /// Nothing in it exists anywhere else.
    Delete,
    /// It is no longer there: nothing to delete.
    Gone,
    /// It holds work, or could not be checked, with the error.
    Keep(&'static str, Option<String>),
}

/// Whether the archive of the landed graft `r` can be deleted. One that
/// cannot be verified as the graft's or checked is kept. The caller holds
/// the graft's lock.
fn judge_merged_archive(p: &Project, r: &Record) -> Verdict {
    let unreadable = |error: anyhow::Error| Verdict::Keep("unreadable", Some(format!("{error:#}")));
    let archive = match recorded_archive(p, r) {
        Ok(archive) => archive,
        Err(error) => return unreadable(error),
    };
    match fs::symlink_metadata(&archive) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Verdict::Gone,
        Err(error) => return unreadable(error.into()),
        Ok(_) => {}
    }
    if let Err(error) = verify_checkout(p, r, &archive) {
        return unreadable(error);
    }
    let tip = r.plan.as_ref().map(|plan| plan.tip.as_str());
    match super::space::unique_work(r, &archive, &p.repo, tip) {
        Ok(found) if found.is_empty() => Verdict::Delete,
        Ok(_) => Verdict::Keep("unmerged_work", None),
        Err(error) => unreadable(error),
    }
}

/// Delete the archive of the landed graft `r`, judged to hold nothing
/// unique, or finish its `journaled` deletion. One whose deletion cannot
/// start or finish is an error. The caller holds the graft's lock.
fn discard_merged_archive(p: &Project, r: &mut Record, journaled: bool) -> Result<()> {
    if !journaled {
        ensure_unoccupied(&discard_path(p, r, false)?)?;
        r.transition = Some(Transition::Discard {
            status: Status::Landed,
            seen: None,
        });
        persist(p, r)?;
    }
    resume(p, r)
}

/// The prefix an archive's directory takes while `prune --purge-archives`
/// deletes it, so an interrupted deletion is finished by the next one.
const PURGING: &str = ".purging-";

/// The archives `prune --purge-archives` deletes. They are found before prune
/// archives anything, so a graft the same run archives is never among them,
/// and a preview names what `--apply` deletes.
pub struct ArchivePurge {
    days: u64,
    cutoff: u64,
    archives: Vec<Purgeable>,
}

/// One retired graft an [`ArchivePurge`] deletes: its archive, if it has
/// one, and its record.
struct Purgeable {
    name: String,
    id: String,
    archived_at: u64,
    /// None for a graft whose files were already deleted.
    path: Option<PathBuf>,
}

impl Purgeable {
    fn of(r: &Record, archived_at: u64) -> Self {
        Self {
            name: r.name.clone(),
            id: r.id.clone(),
            archived_at,
            path: r.archive.clone(),
        }
    }

    fn report(&self) -> Value {
        json!({"name": self.name, "id": self.id, "archived_at": self.archived_at, "path": self.path})
    }
}

impl ArchivePurge {
    /// The age in days the archives were found with.
    pub fn days(&self) -> u64 {
        self.days
    }

    /// Each archive, with its name, ID, archive time and path.
    pub fn report(&self) -> Vec<Value> {
        self.archives.iter().map(Purgeable::report).collect()
    }
}

/// The directory Graft keeps archives in, if there is one. Like every other
/// command, the purge refuses one that is not Graft's own directory, such as
/// a symbolic link to another. A project without a graft root, one that never
/// had a graft or whose root was moved away, has none.
fn owned_archives(p: &Project) -> Result<Option<PathBuf>> {
    if !exists(&p.root)? {
        return Ok(None);
    }
    let parent = workspaces(p, false)?.join(ARCHIVES);
    if !exists(&parent)? {
        return Ok(None);
    }
    marked_dir(&parent, p.id(), false)?;
    Ok(Some(parent))
}

/// Whether `path` is a directory a purge set aside: an ordinary directory,
/// not a link to one.
fn set_aside(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(metadata.is_dir() && !is_reparse_point(&metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// Whether a purge set the archive of graft `id` at `archive` aside and
/// stopped before removing its record: the archive is gone and the directory
/// it was moved to is there. Anything that cannot be checked counts as not.
fn purge_unfinished(archive: &Path, id: &str) -> bool {
    !exists(archive).unwrap_or(true)
        && archive.parent().is_some_and(|parent| {
            set_aside(&parent.join(format!("{PURGING}{id}"))).unwrap_or(false)
        })
}

/// When retired graft `r`'s recovery period started, if it may be purged:
/// that was at or before `cutoff`, or an earlier purge of its archive was
/// interrupted. The period starts when Graft archives the graft or deletes
/// its files. For a graft an earlier version retired it starts when a
/// cleanup first sees it ([`start_expiry`]), `now` for one none has seen
/// yet. Records being changed, and those whose archive is not where Graft
/// keeps archives, are left alone.
fn purgeable(p: &Project, r: &Record, cutoff: u64, now: u64) -> Option<u64> {
    if !r.status.retired() || r.transition.is_some() {
        return None;
    }
    let archived = if r.expiring {
        r.archived.unwrap_or(r.heartbeat)
    } else {
        now
    };
    match &r.archive {
        // Only the record of a deleted graft is left to expire.
        None => archived <= cutoff,
        Some(archive) => {
            archive_path(p, r, false).ok().as_ref() == Some(archive)
                && (archived <= cutoff || purge_unfinished(archive, &r.id))
        }
    }
    .then_some(archived)
}

/// Start the recovery period of each retired graft an earlier version of
/// Graft retired, now, the first time a cleanup sees it: such a graft never
/// expired before, so it keeps the whole period instead of expiring at once
/// by its age. Each record is written whole, so an interrupted pass leaves
/// the rest to the next cleanup, which starts their period later. Records
/// being changed are left until they are not.
pub(super) fn start_expiry(p: &Project) -> Result<()> {
    let at = now();
    for mut r in records(p)? {
        if r.status.retired() && !r.expiring && r.transition.is_none() {
            r.archived = Some(at);
            r.expiring = true;
            persist(p, &r)?;
        }
    }
    Ok(())
}

/// Remove the record of graft `id`, the last trace of it once its archive is
/// set aside.
fn remove_record(p: &Project, id: &str) -> Result<()> {
    let records = record_directory(p, false)?;
    fs::remove_file(records.join(format!("{id}.json")))?;
    sync_directory(&records)
}

/// The retired grafts archived or deleted at least `days` days ago, and the
/// archives an interrupted purge set aside whatever their age. Damaged
/// records are left alone.
pub fn archives_to_purge(p: &Project, days: u64) -> Result<ArchivePurge> {
    let at = now();
    let cutoff = at.saturating_sub(days.saturating_mul(24 * 60 * 60));
    let mut archives = Vec::new();
    if owned_archives(p)?.is_some() {
        for r in records(p)? {
            if let Some(archived_at) = purgeable(p, &r, cutoff, at) {
                archives.push(Purgeable::of(&r, archived_at));
            }
        }
    }
    Ok(ArchivePurge {
        days,
        cutoff,
        archives,
    })
}

/// Set each archive of `purge` aside and remove its record, so the graft can
/// no longer be restored and its recovery lease no longer works, after
/// finishing any purge an earlier one left unfinished. A graft whose files
/// were already deleted loses only its record. A record that has changed
/// since `purge` was found is left alone. Each graft is added to `purged`
/// once its record is gone, so a caller still has the report of those
/// purged before an error. The trees set aside are deleted afterwards, by
/// [`delete_set_aside`], without the project lock.
pub fn purge_archives(p: &Project, purge: &ArchivePurge, purged: &mut Vec<Value>) -> Result<()> {
    let Some(parent) = owned_archives(p)? else {
        return Ok(());
    };
    let current = records(p)?;
    for entry in fs::read_dir(&parent)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(id) = name.strip_prefix(PURGING) else {
            continue;
        };
        // Only a directory a purge set aside is deleted: a link is not
        // followed, and anything else is not Graft's.
        if !set_aside(&entry.path())? {
            continue;
        }
        // A purge stopped before it removed the record leaves the graft in
        // `list` with no archive to restore. Its record goes now, and with
        // it [`delete_set_aside`] takes the directory. A record whose
        // archive is back in place, or whose graft was restored, is kept.
        if let Some(r) = current.iter().find(|r| r.id == id)
            && let Some(archived_at) = purgeable(p, r, 0, now())
            && r.archive
                .as_deref()
                .is_some_and(|archive| purge_unfinished(archive, id))
        {
            remove_record(p, id)?;
            purged.push(Purgeable::of(r, archived_at).report());
        }
    }
    let current = records(p)?;
    for planned in &purge.archives {
        let Some(r) = current.iter().find(|r| r.id == planned.id) else {
            continue;
        };
        if purgeable(p, r, purge.cutoff, now()) != Some(planned.archived_at) {
            continue;
        }
        // The archive leaves its place first, so no restore can find a
        // record whose archive is half deleted; then the record goes.
        if let Some(archive) = r.archive.as_ref()
            && exists(archive)?
        {
            let doomed = parent.join(format!("{PURGING}{}", r.id));
            fs::rename(archive, &doomed)
                .with_context(|| format!("set aside the archive at {}", archive.display()))?;
            sync_directory(&parent)?;
        }
        remove_record(p, &r.id)?;
        purged.push(planned.report());
    }
    Ok(())
}

/// Delete the trees set aside in the archives directory once nothing can
/// still need them: ignored files a graft shed, always; a deleted graft's
/// files once its deletion is no longer journaled (the journal finishes it,
/// and may put the files back); a purged archive once its record is gone.
/// Only real directories are deleted, never through a link. It runs without
/// the project lock, so it reads the directory again until a pass deletes
/// nothing, taking trees set aside meanwhile. A tree that fails is reported
/// in `failed` and the rest go on.
pub(super) fn delete_set_aside(p: &Project) -> Result<Value> {
    let Some(parent) = owned_archives(p)? else {
        return Ok(json!({"directories": 0, "failed": []}));
    };
    let mut directories = 0usize;
    let mut failed: Vec<Value> = Vec::new();
    let mut tried = HashSet::new();
    loop {
        let mut deleted = false;
        let mut names = Vec::new();
        for entry in fs::read_dir(&parent)? {
            names.push(entry?.file_name());
        }
        for name in names {
            let path = parent.join(&name);
            if tried.contains(&path) {
                continue;
            }
            let attempt = set_aside_unneeded(p, &name.to_string_lossy()).and_then(|unneeded| {
                if unneeded && set_aside(&path)? {
                    remove_tree(&path)?;
                    return Ok(true);
                }
                Ok(false)
            });
            match attempt {
                Ok(false) => {}
                Ok(true) => {
                    directories += 1;
                    deleted = true;
                }
                Err(error) => {
                    tried.insert(path.clone());
                    failed.push(json!({"path": path, "error": format!("{error:#}")}));
                }
            }
        }
        if !deleted {
            break;
        }
    }
    Ok(json!({"directories": directories, "failed": failed}))
}

/// The trees set aside that [`delete_set_aside`] would delete now.
pub(super) fn set_aside_pending(p: &Project) -> Result<Vec<PathBuf>> {
    let Some(parent) = owned_archives(p)? else {
        return Ok(Vec::new());
    };
    let mut pending = Vec::new();
    for entry in fs::read_dir(&parent)? {
        let name = entry?.file_name();
        let path = parent.join(&name);
        if set_aside_unneeded(p, &name.to_string_lossy())? && set_aside(&path)? {
            pending.push(path);
        }
    }
    Ok(pending)
}

/// Whether the entry `name` of the archives directory is a tree set aside
/// that nothing can still need, judged by its name and the record it names.
/// A record that exists but cannot be read counts as still needing it.
fn set_aside_unneeded(p: &Project, name: &str) -> Result<bool> {
    if name.starts_with(IGNORED) {
        return Ok(true);
    }
    let (id, journaled) = if let Some(id) = name.strip_prefix(DISCARDING) {
        (id, true)
    } else if let Some(id) = name.strip_prefix(PURGING) {
        (id, false)
    } else {
        return Ok(false);
    };
    let records = record_directory(p, false)?;
    let file = records.join(format!("{id}.json"));
    match fs::symlink_metadata(&file) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error.into()),
        Ok(_) => {}
    }
    if !journaled {
        return Ok(false);
    }
    let Ok(r) = read_record(&records, id) else {
        return Ok(false);
    };
    Ok(!matches!(r.transition, Some(Transition::Discard { .. })))
}

/// Delete the directory tree at `path`. Git marks its object files read-only,
/// which Windows refuses to delete, so they are made writable first there.
fn remove_tree(path: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        fn writable(path: &Path) -> io::Result<()> {
            let metadata = fs::symlink_metadata(path)?;
            if metadata.is_dir() {
                for entry in fs::read_dir(path)? {
                    writable(&entry?.path())?;
                }
            }
            let mut permissions = metadata.permissions();
            if permissions.readonly() {
                #[allow(clippy::permissions_set_readonly_false)]
                permissions.set_readonly(false);
                fs::set_permissions(path, permissions)?;
            }
            Ok(())
        }
        match writable(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            made => made.with_context(|| format!("make {} deletable", path.display()))?,
        }
    }
    // A tree another cleanup deleted meanwhile is deleted.
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        removed => removed.with_context(|| format!("delete {}", path.display())),
    }
}

#[cfg(test)]
pub fn prune(p: &Project, apply: bool) -> Result<Vec<Summary>> {
    prune_with(p, apply, None, &mut |_: &Record| Ok(Vec::new()))
}

/// The archives `prune --purge-archives DAYS` finds and, with `apply`,
/// deletes, found and deleted in one step.
#[cfg(test)]
pub fn purge_archived(p: &Project, days: u64, apply: bool) -> Result<Vec<Value>> {
    let purge = archives_to_purge(p, days)?;
    if !apply {
        return Ok(purge.report());
    }
    let mut purged = Vec::new();
    purge_archives(p, &purge, &mut purged)?;
    delete_set_aside(p)?;
    Ok(purged)
}

/// Delete expired grafts with nothing unique, and slim those kept for their
/// work down to it. With `archive_idle` seconds, archive instead those kept
/// for their work that have been idle that long (see [`idle_refusal`]).
/// Archives, foreign paths and refs are retained. A preview performs the
/// same checks without writing, and never calls the host's `pre_archive`.
/// An error on one graft is reported on that graft, and prune goes on.
pub(super) fn prune_with(
    p: &Project,
    apply: bool,
    archive_idle: Option<u64>,
    host: &mut dyn PruneHost,
) -> Result<Vec<Summary>> {
    let mut result = Vec::new();
    let mut records = scan(p)?.records;
    let ids: Vec<String> = records.iter().map(|r| r.id.clone()).collect();
    for id in ids {
        let Some(mut r) = records.iter().find(|r| r.id == id).cloned() else {
            continue;
        };
        if r.status.retired() || now().saturating_sub(r.heartbeat) < LEASE_SECS {
            continue;
        }
        let mut hooks = Vec::new();
        let mut slimmed = None;
        let mut idle = IdleArchive {
            after: archive_idle,
            ..IdleArchive::default()
        };
        let pruned = prune_one(p, &mut r, apply, host, &mut hooks, &mut slimmed, &mut idle);
        let mut entry = match pruned {
            Ok((reason, available, error)) => Summary {
                error,
                slimmed,
                recovery_lease: idle.recovery_lease,
                not_archived: idle.refused,
                ..summary(&r, available, Some(reason))
            },
            // Without the project lock, prune must not go on to other grafts.
            Err(error) if error.is::<super::hook::Unlocked>() => return Err(error),
            Err(error) => Summary {
                error: Some(format!("{error:#}")),
                ..summary(&r, false, Some("error"))
            },
        };
        // The project lock may have been released while a hook ran or
        // between grafts. Other grafts can have been renewed, retired or
        // changed since, so judge each of the rest by its record as it is now.
        if host.between()? || !hooks.is_empty() {
            records = scan(p)?.records;
        }
        entry.archived_attempts = attempts_of(&records, &r);
        entry.hooks = hooks;
        result.push(entry);
    }
    Ok(result)
}

/// Why an expired graft is kept, if it is, and whether it may be slimmed,
/// judged from its files and refs.
fn eligibility(p: &Project, r: &Record, detached: Option<usize>) -> (Option<&'static str>, bool) {
    prune_eligibility(p, r, detached).unwrap_or((Some("git_state_unverified"), false))
}

/// What `prune --archive-idle` asks of one graft, and what came of it.
#[derive(Default)]
struct IdleArchive {
    /// How long, in seconds, a graft kept for its work must have been idle
    /// to be archived; None when not asked.
    after: Option<u64>,
    /// Why the graft was kept active instead.
    refused: Option<&'static str>,
    /// The lease that restores the graft once archived.
    recovery_lease: Option<String>,
}

/// Why `prune --archive-idle` keeps the graft `r` active, or None when it
/// has been idle at least `secs`: no command with its lease, no Git change
/// and no change to a file holding its work in that time, and no process
/// working in it.
fn idle_refusal(r: &Record, secs: u64) -> Result<Option<&'static str>> {
    if now().saturating_sub(last_activity(r)?) < secs {
        return Ok(Some("recently_active"));
    }
    if crate::process::working_in(&r.path)?.is_some() {
        return Ok(Some("in_use"));
    }
    Ok(None)
}

/// When the graft `r` was last used, in Unix seconds: its last command with
/// its lease (its creation renews it too), the last change to its Git metadata (HEAD, the
/// index, refs and their logs), or the last change to a file holding its
/// work. Ignored files, such as build output, do not count; a build still
/// running works in the graft, which [`idle_refusal`] checks.
fn last_activity(r: &Record) -> Result<u64> {
    fn walk(path: &Path, last: &mut SystemTime) -> Result<()> {
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        *last = (*last).max(metadata.modified()?);
        if metadata.is_dir() {
            for entry in fs::read_dir(path)? {
                walk(&entry?.path(), last)?;
            }
        }
        Ok(())
    }
    let mut last = SystemTime::UNIX_EPOCH;
    let git = r.path.join(".git");
    for name in [
        "HEAD",
        "index",
        "ORIG_HEAD",
        "FETCH_HEAD",
        "packed-refs",
        "refs",
        "logs",
    ] {
        walk(&git.join(name), &mut last)?;
    }
    for change in git::edits(&r.path)? {
        let path = r.path.join(&change.path);
        match fs::symlink_metadata(&path) {
            Ok(metadata) => last = last.max(metadata.modified()?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    let changed = last
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    Ok(changed.max(r.heartbeat))
}

/// [`prune_one`] for a creation that never finished, whose `add` may have
/// been killed before anybody read its lease. It is archived whole, as a
/// retry of its request would, and the request can still be retried. No hook
/// runs, as none has set the graft up. `unverified` says why its path does
/// not hold it.
fn prune_unfinished(
    p: &Project,
    r: &mut Record,
    apply: bool,
    unverified: Option<String>,
) -> Result<(&'static str, bool, Option<String>)> {
    let _lock = match open_existing_lock(p, &r.name) {
        // An `add` that is still building it holds the lock.
        Err(error) if is_busy(&error) => return Ok(("busy", unverified.is_none(), None)),
        locked => locked?,
    };
    // An `add` that finished or replaced it since the records were read did
    // so under this lock.
    match matching_record(&record_directory(p, false)?, r) {
        Ok(stored) => *r = stored,
        Err(_) => return Ok(("busy", unverified.is_none(), None)),
    }
    // One stopped before it reached its path is still where it was staged.
    let staged = match &r.transition {
        Some(Transition::Place { from }) => {
            placement_source(&workspaces(p, false)?, r, from)?;
            verify_endpoint(p, r, from).is_ok()
        }
        _ => false,
    };
    if !staged && unverified.is_some() {
        return Ok(("missing_or_replaced", false, unverified));
    }
    if !apply {
        return Ok(("archive_eligible", unverified.is_none(), None));
    }
    // Checked before the lease changes, so a graft that cannot be archived
    // keeps the one its request has.
    retirement_destination(p, r)?;
    if r.superseded_by.is_none() {
        supersede(p, r)?;
    }
    begin_retirement(p, r, Status::Dropped, None, Keep::Archive)?;
    Ok(("archived", false, None))
}

/// The prune reason for one expired graft, whether it is available, and why
/// its checkout could not be verified when it is missing or replaced, or
/// could not be slimmed. The report of a `pre-archive` hook run for the
/// graft is added to `hooks`, and for a graft kept for its work, how many
/// ignored paths were or would be discarded is set in `slimmed`.
fn prune_one(
    p: &Project,
    r: &mut Record,
    apply: bool,
    host: &mut dyn PruneHost,
    hooks: &mut Vec<Value>,
    slimmed: &mut Option<usize>,
    idle: &mut IdleArchive,
) -> Result<(&'static str, bool, Option<String>)> {
    if apply && r.retiring_to() == Some(Status::Dropped) {
        let _lock = open_existing_lock(p, &r.name)?;
        let done = if matches!(r.transition, Some(Transition::Discard { .. })) {
            "deleted"
        } else {
            "archived"
        };
        return match resume(p, r) {
            // A deletion whose graft changed once set aside archived it.
            Ok(()) if r.archive.is_some() => Ok(("archived", false, None)),
            Ok(()) => Ok((done, false, None)),
            Err(error) if is_nested_git_error(&error) => Ok(("nested_git_metadata", false, None)),
            Err(error) => Err(error),
        };
    }
    let endpoint =
        registered_path(p, &r.name, &r.path).and_then(|()| verify_endpoint(p, r, &r.path));
    let available = endpoint.is_ok();
    let mut unslimmed = None;
    let unverified = endpoint.as_ref().err().map(|error| format!("{error:#}"));
    let reason = if r.locked.is_some() {
        "locked"
    } else if r.status == Status::Pending && r.retiring_to().is_none() {
        return prune_unfinished(p, r, apply, unverified);
    } else if r.plan.is_some() || r.transition.is_some() || r.status == Status::Pending {
        "transition_in_progress"
    } else if !available {
        return Ok(("missing_or_replaced", false, unverified));
    } else {
        match open_existing_lock(p, &r.name) {
            Ok(_lock) => {
                let root = workspaces(p, false)?;
                let archives = root.join(ARCHIVES);
                // Where a deletion sets the graft aside first.
                let aside = if exists(&archives)? {
                    discard_path(p, r, false)?
                } else {
                    archives
                };
                if !same_filesystem(&r.path, &aside)? {
                    "different_filesystem"
                } else if exists(&aside)? {
                    "archive_occupied"
                } else {
                    // Read before the graft is judged, so a deletion can
                    // tell whether it changed since.
                    let mut seen = git_state(&r.path).ok();
                    let (mut reason, mut slim) = eligibility(p, r, endpoint?);
                    // The owner's --archive-idle archives a graft kept for
                    // its work once idle, judged before any hook runs, as a
                    // hook may touch its files.
                    if let Some(after) = idle.after
                        && matches!(reason, Some("dirty" | "changed"))
                    {
                        idle.refused =
                            idle_refusal(r, after).unwrap_or(Some("activity_unverified"));
                    }
                    let archive = idle.after.is_some() && idle.refused.is_none();
                    // The hook runs for a graft prune would delete or
                    // archive, and for one kept back only by untracked files,
                    // which may be the hook's own to remove. A graft kept for
                    // changes to tracked files, an operation in progress, its
                    // commits, refs or stash is left as it is, hook unrun.
                    if apply
                        && (reason.is_none()
                            || archive && matches!(reason, Some("dirty" | "changed"))
                            || reason == Some("dirty") && hook_may_clear(p, r).unwrap_or(false))
                    {
                        let entries = host.pre_archive(r)?;
                        if !entries.is_empty() {
                            let failed = entries.iter().any(|entry| entry["status"] == "failed");
                            let skipped = entries.iter().any(|entry| entry["status"] == "skipped");
                            hooks.extend(entries);
                            (reason, slim) = if failed {
                                (Some("hook_failed"), false)
                            } else if skipped {
                                // A hook that did not run may have had
                                // something to save first: keep the graft
                                // as it is.
                                (Some("hooks_not_run"), false)
                            } else {
                                // The hooks had the graft to themselves; check
                                // again that it is still the checkout Graft created.
                                seen = git_state(&r.path).ok();
                                eligibility(p, r, verify_endpoint(p, r, &r.path)?)
                            };
                        }
                    }
                    // A graft kept for its work loses only its disposable
                    // ignored files, and keeps its lease. Slimming runs no hook.
                    if slim {
                        let discarded = if apply {
                            super::space::discard_ignored(p, r)
                        } else {
                            super::space::disposable_ignored(r, &r.path).map(|found| found.len())
                        };
                        match discarded {
                            Ok(count) => *slimmed = Some(count),
                            Err(error) => {
                                unslimmed = Some(format!("{error:#}"));
                            }
                        }
                    }
                    match (reason, seen) {
                        (Some("dirty" | "changed"), _) if archive && apply => {
                            begin_retirement(p, r, Status::Dropped, None, Keep::Archive)?;
                            idle.recovery_lease = Some(r.lease.clone());
                            "archived"
                        }
                        (Some("dirty" | "changed"), _) if archive => "archive_eligible",
                        (Some(reason), _) => reason,
                        (None, None) => "git_state_unverified",
                        (None, Some(seen)) if apply => {
                            begin_retirement(p, r, Status::Dropped, None, Keep::Nothing { seen })?;
                            // One that changed once set aside is archived.
                            if r.archive.is_some() {
                                "archived"
                            } else {
                                "deleted"
                            }
                        }
                        (None, Some(_)) => "eligible",
                    }
                }
            }
            Err(error) if crate::api::error_json(&error)["code"] == "workspace_busy" => "busy",
            Err(error) => return Err(error),
        }
    };
    Ok((reason, available && !r.status.retired(), unslimmed))
}

#[cfg(test)]
pub(in crate::workspace) mod tests {
    use super::*;

    pub(in crate::workspace) struct Fixture {
        temp: tempfile::TempDir,
        pub(in crate::workspace) project: Project,
        _lock: File,
    }

    impl Fixture {
        pub(in crate::workspace) fn new() -> Result<Self> {
            let temp = tempfile::tempdir()?;
            let primary = temp.path().join("primary");
            fs::create_dir(&primary)?;
            git::bytes(&primary, &["init", "-q", "--template=", "-b", "main"])?;
            let (project, _lock) = Project::open(&primary)?;
            Ok(Self {
                temp,
                project,
                _lock,
            })
        }

        /// The project lock the fixture holds, as a command holds it.
        pub(in crate::workspace) fn lock(&self) -> &File {
            &self._lock
        }

        pub(in crate::workspace) fn workspace(&self, name: &str) -> Result<Record> {
            let mut record = reserve(&self.project, name, None, None, Some("agent"), Value::Null)?;
            // Like `add`, release the reservation's index lock once built.
            crate::storage::release_index(&record.path.join(".git"))?;
            git::bytes(&record.path, &["init", "-q", "--template=", "-b", "agent"])?;
            for (key, value) in [
                ("user.name", "Registry Fixture"),
                ("user.email", "registry@example.invalid"),
                ("commit.gpgsign", "false"),
                ("core.hooksPath", "disabled-hooks"),
            ] {
                git::bytes(&record.path, &["config", key, value])?;
            }
            finish(&self.project, &mut record)?;
            Ok(record)
        }

        /// A graft whose branch starts at a commit of the primary, as `add`
        /// creates it, with its heartbeat expired so prune considers it.
        pub(in crate::workspace) fn expired_at_base(&self, name: &str) -> Result<Record> {
            let primary = &self.project.repo;
            if git::raw(primary, &["rev-parse", "--verify", "--quiet", "HEAD"])?
                .status
                .code()
                == Some(1)
            {
                fs::write(primary.join("tracked"), "base\n")?;
                git::bytes(primary, &["add", "tracked"])?;
                git::bytes(
                    primary,
                    &[
                        "-c",
                        "user.name=Registry Fixture",
                        "-c",
                        "user.email=registry@example.invalid",
                        "commit",
                        "-qm",
                        "base",
                    ],
                )?;
            }
            let base = git::oid(primary, "HEAD")?;
            let mut record = reserve(
                &self.project,
                name,
                None,
                Some(&base),
                Some("agent"),
                Value::Null,
            )?;
            let path = record.path.clone();
            crate::storage::release_index(&path.join(".git"))?;
            git::bytes(&path, &["init", "-q", "--template=", "-b", "agent"])?;
            for (key, value) in [
                ("user.name", "Registry Fixture"),
                ("user.email", "registry@example.invalid"),
                ("commit.gpgsign", "false"),
                ("core.hooksPath", "disabled-hooks"),
            ] {
                git::bytes(&path, &["config", key, value])?;
            }
            git::bytes(&path, &["fetch", "-q", git::path_str(primary)?, "HEAD"])?;
            git::bytes(&path, &["reset", "-q", "--hard", &base])?;
            finish(&self.project, &mut record)?;
            record.heartbeat = 0;
            persist(&self.project, &record)?;
            Ok(record)
        }
    }

    /// Everything a person could lose in a graft: every ref with its target,
    /// the stash, the index and the status of every file, ignored included.
    pub(in crate::workspace) fn work_in(path: &Path) -> Result<String> {
        Ok([
            git::text(path, &["for-each-ref", "--format=%(refname) %(objectname)"])?,
            git::text(path, &["rev-parse", "HEAD"]).unwrap_or_default(),
            git::text(path, &["ls-files", "--stage", "--debug"])?,
            git::text(path, &["status", "--porcelain=v1", "--ignored=matching"])?,
        ]
        .join("\n--\n"))
    }

    pub(in crate::workspace) fn code(error: &anyhow::Error) -> String {
        crate::api::error_json(error)["code"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }

    /// Give the fixture graft `r` the add request a real graft records.
    fn recorded(p: &Project, r: &Record) -> Result<()> {
        let mut r = load(p, &r.name)?;
        r.request = json!({"name": r.name});
        persist(p, &r)
    }

    fn record_file(p: &Project, r: &Record) -> Result<PathBuf> {
        Ok(state_dir(p, false)?
            .join("records")
            .join(format!("{}.json", r.id)))
    }

    #[test]
    fn prune_and_remove_keep_every_kind_of_unmerged_work() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let clean = f.expired_at_base("clean")?;
        // Each graft also holds ignored build output. Its work is recorded
        // without it (`bare`) and with it (`full`).
        let mut cases = Vec::new();
        let mut case = |name: &str, setup: &dyn Fn(&Path) -> Result<()>| -> Result<()> {
            let r = f.expired_at_base(name)?;
            setup(&r.path)?;
            let bare = work_in(&r.path)?;
            build_at(&r.path)?;
            cases.push((r.clone(), bare, work_in(&r.path)?));
            Ok(())
        };
        let commit = |path: &Path| -> Result<()> {
            fs::write(path.join("tracked"), "unmerged\n")?;
            git::bytes(path, &["commit", "-qam", "unmerged"])?;
            Ok(())
        };
        case("commit", &commit)?;
        case("branch", &|path| {
            git::bytes(path, &["branch", "extra"])?;
            Ok(())
        })?;
        case("tag", &|path| {
            git::bytes(path, &["tag", "v1"])?;
            Ok(())
        })?;
        case("stash", &|path| {
            fs::write(path.join("tracked"), "stashed edit\n")?;
            git::bytes(path, &["stash", "push", "-q"])?;
            Ok(())
        })?;
        case("detached", &|path| {
            git::bytes(path, &["checkout", "-q", "--detach"])?;
            commit(path)
        })?;
        case("ignored", &|_| Ok(()))?;
        case("staged", &|path| {
            fs::write(path.join("new"), "staged only")?;
            git::bytes(path, &["add", "new"])?;
            Ok(())
        })?;
        case("untracked", &|path| {
            fs::write(path.join("notes"), "untracked")?;
            Ok(())
        })?;
        case("gitbusy", &|path| {
            fs::write(path.join(".git/index.lock"), "")?;
            Ok(())
        })?;
        let locked = f.expired_at_base("locked")?;
        let bare = work_in(&locked.path)?;
        build_at(&locked.path)?;
        lock(p, &locked.name, &locked.lease, Some("keep"))?;
        cases.push((load(p, "locked")?, bare, work_in(&locked.path)?));
        let busy = f.expired_at_base("busy")?;
        let bare = work_in(&busy.path)?;
        build_at(&busy.path)?;
        cases.push((busy.clone(), bare, work_in(&busy.path)?));

        // A graft kept for its work is slimmed of its ignored files; one
        // kept locked, busy or mid-operation is left untouched.
        let expected = [
            ("branch", "changed", Some(1)),
            ("busy", "busy", None),
            ("clean", "eligible", None),
            ("commit", "changed", Some(1)),
            ("detached", "changed", Some(1)),
            ("gitbusy", "dirty", None),
            ("ignored", "eligible", None),
            ("locked", "locked", None),
            ("staged", "dirty", Some(1)),
            ("stash", "changed", Some(1)),
            ("tag", "changed", Some(1)),
            ("untracked", "dirty", Some(1)),
        ];
        // `exec` holds the graft lock for as long as its program runs.
        let held = workspace_lock(p, &busy.name)?;
        for apply in [false, true] {
            let reasons = prune(p, apply)?;
            let reasons: Vec<_> = reasons
                .iter()
                .map(|s| (s.name.as_str(), s.reason.unwrap_or_default(), s.slimmed))
                .collect();
            let mut wanted = expected.to_vec();
            if apply {
                // Ignored build output is not work: the graft goes.
                wanted[2].1 = "deleted";
                wanted[6].1 = "deleted";
            }
            assert_eq!(reasons, wanted);
            for (r, bare, full) in &cases {
                if apply && r.name == "ignored" {
                    assert!(!r.path.exists());
                    continue;
                }
                let slimmed = expected
                    .iter()
                    .any(|(name, _, slimmed)| *name == r.name && slimmed.is_some());
                let after = if apply && slimmed { bare } else { full };
                assert_eq!(&work_in(&r.path)?, after, "prune changed {}", r.name);
                assert_eq!(
                    r.path.join("build").exists(),
                    !(apply && slimmed),
                    "{}",
                    r.name
                );
                assert!(authenticate(p, &r.name, &r.lease).is_ok());
            }
        }
        drop(held);
        assert!(!clean.path.exists());

        // `remove` without --discard refuses the same grafts and names the work.
        for (name, found) in [
            ("commit", "commits on branch agent"),
            ("branch", "branch extra"),
            ("tag", "tag v1"),
            ("stash", "a stash"),
            ("detached", "HEAD is detached, commits on the detached HEAD"),
        ] {
            let r = load(p, name)?;
            let error = require_merged(&r, &p.repo).unwrap_err();
            assert_eq!(code(&error), "unmerged_work");
            assert!(format!("{error:#}").contains(found), "{name}: {error:#}");
            assert!(!format!("{error:#}").contains(&r.lease));
        }
        require_merged(&load(p, "busy")?, &p.repo)?;
        Ok(())
    }

    /// Ignore `build/` in graft `r` and fill it with build output.
    fn build_output(r: &Record) -> Result<()> {
        build_at(&r.path)
    }

    /// Ignore `build/` in the graft at `path` and fill it with build output.
    fn build_at(path: &Path) -> Result<()> {
        fs::create_dir_all(path.join(".git/info"))?;
        fs::write(path.join(".git/info/exclude"), "build/\n")?;
        fs::create_dir(path.join("build"))?;
        fs::write(path.join("build/output"), "build output")?;
        Ok(())
    }

    #[test]
    fn grafts_kept_untouched_are_never_slimmed() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        // Kept only by untracked files, so the hook runs for each.
        let refused = f.expired_at_base("refused")?;
        let skipped = f.expired_at_base("skipped")?;
        for r in [&refused, &skipped] {
            fs::write(r.path.join("notes"), "untracked")?;
        }
        let nested = f.expired_at_base("nested")?;
        fs::create_dir(nested.path.join("sub"))?;
        git::bytes(&nested.path.join("sub"), &["init", "-q", "--template="])?;
        let linked = f.expired_at_base("linked")?;
        fs::create_dir_all(linked.path.join(".git/worktrees/elsewhere"))?;
        // A merge whose plan is pending.
        let mut merging = f.expired_at_base("merging")?;
        let tip = git::oid(&merging.path, "HEAD")?;
        merging.plan = Some(Plan {
            target: "main".into(),
            old: tip.clone(),
            new: tip.clone(),
            tip,
        });
        save(p, &merging)?;
        let grafts = [&linked, &merging, &nested, &refused, &skipped];
        for r in grafts {
            build_output(r)?;
        }
        let before: Vec<_> = grafts
            .iter()
            .map(|r| work_in(&r.path))
            .collect::<Result<_>>()?;
        let mut hook = |r: &Record| -> Result<Vec<Value>> {
            Ok(match r.name.as_str() {
                "refused" => vec![json!({"event": "pre-archive", "status": "failed"})],
                "skipped" => vec![json!({"event": "pre-archive", "status": "skipped"})],
                _ => Vec::new(),
            })
        };
        for apply in [false, true] {
            let reasons: Vec<_> = prune_with(p, apply, None, &mut hook)?
                .into_iter()
                .map(|s| (s.name, s.reason.unwrap_or_default(), s.slimmed))
                .collect();
            let own =
                |name: &str, reason: &'static str, slimmed| (name.to_owned(), reason, slimmed);
            // A preview runs no hook, so it counts what slimming would take.
            let after_hook = |reason| {
                if apply {
                    (reason, None)
                } else {
                    ("dirty", Some(1))
                }
            };
            let (refused_reason, refused_slim) = after_hook("hook_failed");
            let (skipped_reason, skipped_slim) = after_hook("hooks_not_run");
            assert_eq!(
                reasons,
                [
                    own("linked", "linked_checkouts", None),
                    own("merging", "transition_in_progress", None),
                    own("nested", "nested_git_metadata", None),
                    own("refused", refused_reason, refused_slim),
                    own("skipped", skipped_reason, skipped_slim),
                ]
            );
            for (r, before) in grafts.iter().zip(&before) {
                assert_eq!(&work_in(&r.path)?, before, "prune changed {}", r.name);
                assert!(r.path.join("build/output").exists(), "{}", r.name);
            }
        }
        Ok(())
    }

    fn refs(path: &Path) -> Result<String> {
        git::text(path, &["for-each-ref", "--format=%(refname) %(objectname)"])
    }

    #[test]
    fn prune_slims_expired_grafts_that_hold_work_and_keeps_their_lease() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let r = f.expired_at_base("worked")?;
        fs::write(r.path.join("tracked"), "unmerged\n")?;
        git::bytes(&r.path, &["commit", "-qam", "unmerged"])?;
        build_output(&r)?;
        let (refs_before, head) = (refs(&r.path)?, git::oid(&r.path, "HEAD")?);

        let preview = prune(p, false)?;
        assert_eq!(
            (preview[0].reason, preview[0].slimmed),
            (Some("changed"), Some(1))
        );
        assert!(r.path.join("build/output").exists());

        let applied = prune(p, true)?;
        assert_eq!(
            (applied[0].reason, applied[0].slimmed),
            (Some("changed"), Some(1))
        );
        assert!(!r.path.join("build").exists());
        assert_eq!(refs(&r.path)?, refs_before);
        assert_eq!(git::oid(&r.path, "HEAD")?, head);
        assert_eq!(git::text(&r.path, &["status", "--porcelain"])?, "");
        let kept = authenticate(p, &r.name, &r.lease)?;
        assert_eq!(kept.status, Status::Active);
        // Nothing is left to slim.
        assert_eq!(prune(p, true)?[0].slimmed, Some(0));
        Ok(())
    }

    #[test]
    fn prune_deletes_grafts_whose_commits_a_primary_branch_contains() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let r = f.expired_at_base("merged-elsewhere")?;
        fs::write(r.path.join("tracked"), "merged by Git\n")?;
        git::bytes(&r.path, &["commit", "-qam", "merged by Git"])?;
        let tip = git::oid(&r.path, "HEAD")?;
        assert_eq!(prune(p, false)?[0].reason, Some("changed"));
        let source = r.path.to_str().context("graft path")?;
        git::bytes(&p.repo, &["fetch", "-q", source, "agent:merged-elsewhere"])?;

        let preview = prune(p, false)?;
        assert_eq!(
            (preview[0].reason, preview[0].slimmed),
            (Some("eligible"), None)
        );
        let applied = prune(p, true)?;
        assert_eq!(
            (applied[0].reason, applied[0].slimmed),
            (Some("deleted"), None)
        );
        assert!(!r.path.exists());
        let deleted = load_retired(p, &r.name, &r.lease)?;
        assert_eq!(
            (deleted.status, deleted.archive, deleted.head),
            (Status::Dropped, None, Some(tip))
        );
        assert!(deleted.archived.is_some());
        Ok(())
    }

    /// A prune host that may not run hooks, as an MCP host without
    /// `--allow-exec`: each `pre-archive` hook is reported skipped.
    struct SkippingHost(Vec<String>);

    impl PruneHost for SkippingHost {
        fn pre_archive(&mut self, r: &Record) -> Result<Vec<Value>> {
            self.0.push(r.name.clone());
            Ok(vec![json!({"event": "pre-archive", "status": "skipped"})])
        }

        fn between(&mut self) -> Result<bool> {
            Ok(false)
        }
    }

    #[test]
    fn skipped_hooks_keep_the_graft_untouched() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let built = f.expired_at_base("built")?;
        build_output(&built)?;
        let littered = f.expired_at_base("littered")?;
        build_output(&littered)?;
        fs::write(littered.path.join("made-by-setup"), "the hook's to remove")?;
        let worked = f.expired_at_base("worked")?;
        git::bytes(
            &worked.path,
            &["commit", "-q", "--allow-empty", "-m", "work"],
        )?;
        build_output(&worked)?;
        let before = [work_in(&built.path)?, work_in(&littered.path)?];

        let mut host = SkippingHost(Vec::new());
        let applied = prune_with(p, true, None, &mut host)?;
        let reasons: Vec<_> = applied
            .iter()
            .map(|s| (s.name.as_str(), s.reason.unwrap_or_default(), s.slimmed))
            .collect();
        assert_eq!(
            reasons,
            [
                ("built", "hooks_not_run", None),
                ("littered", "hooks_not_run", None),
                // Slimming runs no hook, so a graft kept for its commits is
                // slimmed whatever the hooks.
                ("worked", "changed", Some(1)),
            ]
        );
        assert_eq!(host.0, ["built", "littered"]);
        assert_eq!([work_in(&built.path)?, work_in(&littered.path)?], before);
        assert!(built.path.join("build/output").exists());
        assert!(!worked.path.join("build").exists());
        for r in [&built, &littered, &worked] {
            assert_eq!(authenticate(p, &r.name, &r.lease)?.status, Status::Active);
        }
        Ok(())
    }

    /// A prune host that renews graft `renew` between grafts, as another
    /// command could while the project lock was released.
    struct RenewingHost<'a> {
        p: &'a Project,
        renew: &'a str,
    }

    impl PruneHost for RenewingHost<'_> {
        fn pre_archive(&mut self, _: &Record) -> Result<Vec<Value>> {
            Ok(Vec::new())
        }

        fn between(&mut self) -> Result<bool> {
            let mut r = load(self.p, self.renew)?;
            r.heartbeat = now();
            persist(self.p, &r)?;
            Ok(true)
        }
    }

    #[test]
    fn prune_reads_records_again_once_the_host_released_the_lock() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let first = f.expired_at_base("a-first")?;
        let renewed = f.expired_at_base("b-renewed")?;
        let applied = prune_with(
            p,
            true,
            None,
            &mut RenewingHost {
                p,
                renew: "b-renewed",
            },
        )?;
        let names: Vec<_> = applied.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["a-first"]);
        assert!(!first.path.exists() && renewed.path.exists());
        Ok(())
    }

    #[test]
    fn landed_archives_with_nothing_unique_are_deleted_once() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let merge = |name: &str, setup: &dyn Fn(&Path) -> Result<()>| -> Result<Record> {
            let mut r = f.expired_at_base(name)?;
            fs::write(r.path.join("tracked"), format!("{name}\n"))?;
            git::bytes(&r.path, &["commit", "-qam", name])?;
            build_output(&r)?;
            setup(&r.path)?;
            // A squash merge leaves the graft's tip in no primary branch.
            let tip = git::oid(&r.path, "HEAD")?;
            r.plan = Some(Plan {
                target: "main".into(),
                old: tip.clone(),
                new: tip.clone(),
                tip,
            });
            save(p, &r)?;
            let _lock = workspace_lock(p, &r.name)?;
            retire(p, &r.name, &r.lease, Status::Landed, None, Keep::Archive)
        };
        let merged = merge("merged", &|_| Ok(()))?;
        let stashed = merge("stashed", &|path| {
            fs::write(path.join("tracked"), "stashed edit\n")?;
            git::bytes(path, &["stash", "push", "-q"])?;
            Ok(())
        })?;
        let tip = merged.plan.as_ref().context("plan")?.tip.clone();
        let (merged_archive, stashed_archive) = (
            merged.archive.clone().context("archive")?,
            stashed.archive.clone().context("archive")?,
        );
        let marker = p.state.join("archives-checked");
        assert!(!marker.exists());
        let expected = [
            json!({"name": "merged", "id": merged.id, "path": merged_archive}),
            json!({"name": "stashed", "id": stashed.id, "path": stashed_archive,
                "kept": "unmerged_work"}),
        ];
        let sorted = |mut report: Vec<Value>| {
            report.sort_by_key(|entry| entry["name"].as_str().map(str::to_owned));
            report
        };

        // A preview names what --apply deletes and keeps, and changes nothing.
        let preview = prune_command(&f, false)?;
        assert_eq!(
            sorted(
                preview["merged_archives"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
            ),
            expected,
            "{preview}"
        );
        assert!(merged_archive.join(".git").is_dir() && !marker.exists());

        let report = delete_merged_archives(p, true)?;
        assert_eq!(sorted(report), expected);
        let deleted = load_retired(p, &merged.name, &merged.lease)?;
        assert_eq!(
            (
                deleted.status,
                deleted.archive,
                deleted.archived,
                deleted.head
            ),
            (Status::Landed, None, merged.archived, Some(tip))
        );
        assert!(!merged_archive.exists());
        let kept = load_retired(p, &stashed.name, &stashed.lease)?;
        assert_eq!(kept.archive.as_ref(), Some(&stashed_archive));
        assert!(stashed_archive.join("build/output").exists());
        assert!(marker.is_file());
        assert_eq!(delete_merged_archives(p, true)?, Vec::<Value>::new());
        Ok(())
    }

    /// A landed graft archived by a merge, with a commit and build output.
    fn merged_archive(
        f: &Fixture,
        name: &str,
        unmerged: bool,
        setup: &dyn Fn(&Path) -> Result<()>,
    ) -> Result<Record> {
        let p = &f.project;
        let mut r = f.expired_at_base(name)?;
        fs::write(r.path.join("tracked"), format!("{name}\n"))?;
        git::bytes(&r.path, &["commit", "-qam", name])?;
        let tip = git::oid(&r.path, "HEAD")?;
        build_output(&r)?;
        setup(&r.path)?;
        r.plan = Some(Plan {
            target: "main".into(),
            old: tip.clone(),
            new: tip.clone(),
            tip,
        });
        save(p, &r)?;
        // `remove --discard` after the merge landed: later commits unmerged.
        let later = if unmerged {
            git::bytes(&r.path, &["commit", "-q", "--allow-empty", "-m", "later"])?;
            Some(git::oid(&r.path, "HEAD")?)
        } else {
            None
        };
        let _lock = workspace_lock(p, &r.name)?;
        retire(
            p,
            &r.name,
            &r.lease,
            Status::Landed,
            later.as_deref(),
            Keep::Archive,
        )
    }

    #[test]
    fn merged_archives_undecided_or_unmerged_are_kept_and_checked_again() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let busy = merged_archive(&f, "busy", false, &|_| Ok(()))?;
        let unmerged = merged_archive(&f, "unmerged", true, &|_| Ok(()))?;
        let mut journaled = merged_archive(&f, "journaled", false, &|_| Ok(()))?;
        let journaled_archive = journaled.archive.clone().context("archive")?;
        journal_discard(p, &mut journaled, Status::Landed)?;
        let marker = p.state.join("archives-checked");

        // An archive deleted by hand has nothing left to delete; one cut
        // short cannot be checked, so it is kept.
        let missing = merged_archive(&f, "missing", false, &|_| Ok(()))?;
        fs::remove_dir_all(missing.archive.as_ref().context("archive")?)?;
        let partial = merged_archive(&f, "partial", false, &|_| Ok(()))?;
        let partial_archive = partial.archive.clone().context("archive")?;
        fs::remove_file(partial_archive.join(".git").join("HEAD"))?;

        // A busy graft is not decided: reported with its error, kept, and
        // checked again next time. The journaled deletion is finished. The
        // others are decided, each reported once.
        let held = workspace_lock(p, &busy.name)?;
        let report = delete_merged_archives(p, true)?;
        let mut names: Vec<_> = report
            .iter()
            .map(|entry| {
                (
                    entry["name"].as_str().unwrap_or_default(),
                    entry["kept"].as_str().unwrap_or_default(),
                    entry.get("error").is_some(),
                )
            })
            .collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                ("busy", "", true),
                ("journaled", "", false),
                ("partial", "unreadable", true),
                ("unmerged", "unmerged_work", false),
            ]
        );
        assert!(partial_archive.is_dir());
        assert!(!marker.exists());
        assert!(busy.archive.as_ref().context("archive")?.is_dir());
        let finished = load_retired(p, &journaled.name, &journaled.lease)?;
        assert_eq!(
            (finished.archive, finished.transition.is_none()),
            (None, true)
        );
        assert!(!journaled_archive.exists());
        drop(held);

        let report = delete_merged_archives(p, true)?;
        assert_eq!(
            report,
            [json!({"name": "busy", "id": busy.id, "path": busy.archive})]
        );
        assert!(marker.is_file());
        assert!(!p.state.join(ARCHIVES_KEPT).exists());
        assert_eq!(delete_merged_archives(p, true)?, Vec::<Value>::new());
        assert!(partial_archive.is_dir());
        // Commits made after the merge landed keep the archive.
        let kept = load_retired(p, &unmerged.name, &unmerged.lease)?;
        assert!(
            kept.archive
                .as_ref()
                .is_some_and(|archive| archive.is_dir())
        );
        Ok(())
    }

    #[test]
    fn a_missing_graft_root_fails_no_cleanup_step_and_decides_nothing() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let nothing = json!({"directories": 0, "failed": []});
        let marker = p.state.join(ARCHIVES_CHECKED);
        // A project that never had a graft.
        assert!(!p.root.exists());
        assert_eq!(delete_merged_archives(p, true)?, Vec::<Value>::new());
        assert!(archives_to_purge(p, 0)?.report().is_empty());
        assert_eq!(delete_set_aside(p)?, nothing);
        assert!(set_aside_pending(p)?.is_empty());
        // A renamed root: the archives in it are checked once it is back.
        let merged = merged_archive(&f, "merged", false, &|_| Ok(()))?;
        let aside = p.root.with_extension("aside");
        fs::rename(&p.root, &aside)?;
        assert_eq!(delete_merged_archives(p, true)?, Vec::<Value>::new());
        assert!(archives_to_purge(p, 0)?.report().is_empty());
        assert_eq!(delete_set_aside(p)?, nothing);
        assert!(!marker.exists() && !p.root.exists());
        fs::rename(&aside, &p.root)?;
        assert_eq!(
            delete_merged_archives(p, true)?,
            [json!({"name": "merged", "id": merged.id, "path": merged.archive})]
        );
        Ok(())
    }

    #[test]
    fn remove_accepts_commits_a_primary_branch_already_contains() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let r = f.expired_at_base("merged-elsewhere")?;
        fs::write(r.path.join("tracked"), "merged by Git\n")?;
        git::bytes(&r.path, &["commit", "-qam", "merged by Git"])?;
        let error = require_merged(&r, &p.repo).unwrap_err();
        assert_eq!(code(&error), "unmerged_work");
        // Merging through plain Git puts the commits in a primary branch.
        let branch = r.branch.clone().context("graft branch")?;
        let source = r.path.to_str().context("graft path")?;
        git::bytes(
            &p.repo,
            &["fetch", "-q", source, &format!("{branch}:merged-elsewhere")],
        )?;
        require_merged(&r, &p.repo)?;
        // A stash still needs the person, whatever the primary contains.
        fs::write(r.path.join("tracked"), "stashed edit\n")?;
        git::bytes(&r.path, &["stash", "push", "-q"])?;
        let error = require_merged(&r, &p.repo).unwrap_err();
        assert_eq!(code(&error), "unmerged_work");
        Ok(())
    }

    #[test]
    fn prune_reports_occupied_archives_and_keeps_going_after_one_graft_fails() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let first = f.expired_at_base("a-first")?;
        let broken = f.expired_at_base("b-broken")?;
        let occupied = f.expired_at_base("c-occupied")?;
        let last = f.expired_at_base("d-last")?;
        // A foreign directory already holds the place this graft's deletion
        // sets it aside at.
        let slot = aside(p, &occupied)?;
        fs::create_dir(&slot)?;
        fs::write(slot.join("foreign"), "keep")?;
        // The graft lock is not a file, so prune cannot check this graft.
        let lock = state_dir(p, false)?.join("locks").join(&broken.name);
        fs::remove_file(&lock)?;
        fs::create_dir(&lock)?;
        let before = work_in(&broken.path)?;

        let applied = prune(p, true)?;
        let reasons: Vec<_> = applied
            .iter()
            .map(|s| (s.name.as_str(), s.reason.unwrap_or_default()))
            .collect();
        assert_eq!(
            reasons,
            [
                ("a-first", "deleted"),
                ("b-broken", "error"),
                ("c-occupied", "archive_occupied"),
                ("d-last", "deleted"),
            ]
        );
        assert!(
            applied[1]
                .error
                .as_deref()
                .is_some_and(|e| e.contains("not an ordinary file"))
        );
        assert!(!first.path.exists() && !last.path.exists());
        assert_eq!(work_in(&broken.path)?, before);
        assert!(occupied.path.exists());
        assert_eq!(fs::read_to_string(slot.join("foreign"))?, "keep");
        Ok(())
    }

    #[test]
    fn a_damaged_record_is_reported_kept_and_isolated_from_other_grafts() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let torn = f.expired_at_base("torn")?;
        let invalid = f.expired_at_base("invalid")?;
        let healthy = f.expired_at_base("healthy")?;
        let torn_file = record_file(p, &torn)?;
        let invalid_file = record_file(p, &invalid)?;
        let full = fs::read(&torn_file)?;
        fs::write(&torn_file, &full[..full.len() / 2])?;
        let mut value: Value = serde_json::from_slice(&fs::read(&invalid_file)?)?;
        value["base"] = json!("not-an-object-id");
        fs::write(&invalid_file, serde_json::to_vec(&value)?)?;
        let torn_bytes = fs::read(&torn_file)?;
        let invalid_bytes = fs::read(&invalid_file)?;

        let damaged = damaged(p)?;
        assert_eq!(damaged.len(), 2);
        let report = serde_json::to_string(&damaged)?;
        assert!(report.contains("full Git object ID"));
        assert!(!report.contains(&torn.lease) && !report.contains(&invalid.lease));
        let named = damaged.iter().find(|d| d.file == invalid_file).unwrap();
        assert_eq!(named.name.as_deref(), Some("invalid"));

        // Other grafts keep working: list and prune.
        let listed: Vec<_> = list(p)?.into_iter().map(|s| s.name).collect();
        assert_eq!(listed, ["healthy"]);
        let pruned = prune(p, true)?;
        assert_eq!(pruned.len(), 1);
        assert_eq!(pruned[0].name, "healthy");
        assert_eq!(pruned[0].reason, Some("deleted"));
        assert!(torn.path.exists() && invalid.path.exists());
        // Every usable graft is deleted, yet caches stay while a damaged
        // record might still use them.
        assert!(has_live(p)?);
        assert_eq!(load_retired(p, "healthy", &healthy.lease)?.archive, None);
        let other = f.expired_at_base("other")?;
        assert!(authenticate(p, &other.name, &other.lease).is_ok());

        // The damaged grafts' own names report the damage and are never reused.
        let error = authenticate(p, "invalid", &invalid.lease).unwrap_err();
        assert_eq!(code(&error), "record_damaged");
        assert!(format!("{error:#}").contains("full Git object ID"));
        let error = reserve(p, "invalid", None, None, Some("agent"), Value::Null).unwrap_err();
        assert_eq!(code(&error), "record_damaged");
        assert_eq!(code(&load(p, "torn").unwrap_err()), "record_damaged");
        assert_eq!(
            code(&restore(p, "torn", &torn.lease).unwrap_err()),
            "record_damaged"
        );
        assert_eq!(fs::read(&torn_file)?, torn_bytes);
        assert_eq!(fs::read(&invalid_file)?, invalid_bytes);

        // A copied record that claims another graft's lease taints both.
        let mut copy: Value = serde_json::from_slice(&fs::read(record_file(p, &other)?)?)?;
        let id = Uuid::new_v4().to_string();
        copy["id"] = json!(id);
        copy["name"] = json!("impostor");
        copy["port"] = json!(49999);
        let copy_file = record_file(p, &other)?.with_file_name(format!("{id}.json"));
        fs::write(&copy_file, serde_json::to_vec(&copy)?)?;
        assert_eq!(
            code(&authenticate(p, "other", &other.lease).unwrap_err()),
            "record_damaged"
        );
        assert_eq!(
            code(&authenticate(p, "impostor", &other.lease).unwrap_err()),
            "record_damaged"
        );
        assert_eq!(
            code(&authenticate(p, "healthy", &healthy.lease).unwrap_err()),
            "graft_archived"
        );
        assert!(other.path.exists());
        Ok(())
    }

    #[test]
    fn purging_archives_deletes_only_those_archived_long_enough_ago() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let (old, recent) = (f.expired_at_base("old")?, f.expired_at_base("recent")?);
        for r in [&old, &recent] {
            let _lock = workspace_lock(p, &r.name)?;
            retire(p, &r.name, &r.lease, Status::Dropped, None, Keep::Archive)?;
        }
        let archived = load_retired(p, &old.name, &old.lease)?;
        assert!(archived.archived.is_some_and(|at| at + 5 >= now()));
        let archive = archived.archive.clone().unwrap();
        // Archived eight days ago, a record without the time counting from
        // its last heartbeat.
        let mut aged = archived.clone();
        aged.archived = None;
        aged.heartbeat = now() - 8 * 24 * 60 * 60;
        persist(p, &aged)?;

        // A preview names it and changes nothing.
        let found = purge_archived(p, 7, false)?;
        assert_eq!(found.len(), 1);
        assert_eq!(
            (&found[0]["name"], &found[0]["path"]),
            (&json!("old"), &json!(archive))
        );
        assert!(archive.is_dir());
        assert!(purge_archived(p, 9, false)?.is_empty());

        // Applied, the archive and its record are gone; the other is kept.
        assert_eq!(purge_archived(p, 7, true)?.len(), 1);
        assert!(!archive.exists());
        assert!(!record_file(p, &archived)?.exists());
        // Its recovery lease no longer finds anything to restore.
        assert!(restore(p, &old.name, &old.lease).is_err());
        assert!(recoverable(p)?.iter().all(|summary| summary.name != "old"));
        assert!(
            load_retired(p, &recent.name, &recent.lease)?
                .archive
                .unwrap()
                .is_dir()
        );
        assert!(purge_archived(p, 7, true)?.is_empty());

        // A deletion interrupted after setting the archive aside is finished.
        let leftover = archive.with_file_name(format!("{PURGING}interrupted"));
        fs::create_dir_all(leftover.join("objects"))?;
        fs::write(leftover.join("objects").join("pack"), "pack")?;
        purge_archived(p, 30, true)?;
        assert!(!leftover.exists());
        // A restored graft has no archive time again.
        let restored = restore(p, &recent.name, &recent.lease)?;
        assert_eq!(restored.archived, None);
        Ok(())
    }

    /// `prune`, or with `apply` `prune --apply`, as the command runs it.
    /// Run the `prune` command under the project lock the fixture holds,
    /// which it releases, then hold the lock again. A second lock through
    /// the same handle would wait forever on Windows.
    fn prune_command(f: &Fixture, apply: bool) -> Result<Value> {
        let reply = super::super::cleanup::prune(
            &f.project,
            &crate::api::Gc {
                apply,
                purge_cache: false,
                purge_archives: None,
                archive_idle: None,
                background: false,
                skip_hooks: false,
            },
            f.lock(),
            None,
            super::super::hook::Policy::Run,
        )?;
        f.lock().lock()?;
        Ok(reply)
    }

    #[test]
    fn archives_an_earlier_graft_made_expire_from_the_first_cleanup_that_sees_them() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let month = now() - 30 * 24 * 60 * 60;
        let mut aged = Vec::new();
        for name in ["earlier", "current"] {
            let r = f.expired_at_base(name)?;
            let _lock = workspace_lock(p, &r.name)?;
            let mut r = retire(p, &r.name, &r.lease, Status::Dropped, None, Keep::Archive)?;
            assert!(r.expiring, "this Graft starts the period when it retires");
            r.archived = Some(month);
            r.heartbeat = month;
            // Graft 0.3.0 recorded the archive time but never expired it.
            r.expiring = name == "current";
            persist(p, &r)?;
            aged.push(r);
        }
        let [earlier, current] = <[Record; 2]>::try_from(aged).unwrap();
        let prune = |apply: bool| prune_command(&f, apply);
        // The preview, which changes nothing, keeps the earlier archive too.
        let preview = prune(false)?;
        assert_eq!(
            names(preview["archives"]["purged"].as_array().unwrap()),
            ["current"]
        );
        assert!(!load_retired(p, &earlier.name, &earlier.lease)?.expiring);
        let started = now();
        let applied = prune(true)?;
        assert_eq!(
            names(applied["archives"]["purged"].as_array().unwrap()),
            ["current"]
        );
        assert!(load_retired(p, &current.name, &current.lease).is_err());
        let seen = load_retired(p, &earlier.name, &earlier.lease)?;
        assert!(seen.expiring && seen.archived.is_some_and(|at| at >= started));
        assert!(earlier.archive.as_ref().unwrap().is_dir());
        // A later cleanup keeps the time the first one recorded.
        let again = prune(true)?;
        assert_eq!(again["archives"]["purged"], json!([]));
        assert_eq!(
            load_retired(p, &earlier.name, &earlier.lease)?.archived,
            seen.archived
        );
        Ok(())
    }

    /// Archive each of `names`, as `remove` does.
    fn archived(f: &Fixture, names: &[&str]) -> Result<Vec<Record>> {
        let p = &f.project;
        names
            .iter()
            .map(|name| {
                let r = f.expired_at_base(name)?;
                let _lock = workspace_lock(p, &r.name)?;
                retire(p, &r.name, &r.lease, Status::Dropped, None, Keep::Archive)?;
                load_retired(p, &r.name, &r.lease)
            })
            .collect()
    }

    fn names(report: &[Value]) -> Vec<String> {
        report
            .iter()
            .filter_map(|entry| Some(entry["name"].as_str()?.to_owned()))
            .collect()
    }

    #[test]
    fn purging_archives_leaves_grafts_archived_or_restored_after_they_were_found() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let [old, back] = <[Record; 2]>::try_from(archived(&f, &["old", "back"])?).unwrap();
        let idle = f.expired_at_base("idle")?;
        let purge = archives_to_purge(p, 0)?;
        let mut found = names(&purge.report());
        found.sort_unstable();
        assert_eq!(found, ["back", "old"]);

        // Prune deletes the expired graft, and another command restores one
        // the purge found, before the purge deletes anything.
        assert_eq!(prune(p, true)?[0].reason, Some("deleted"));
        restore(p, &back.name, &back.lease)?;
        let mut purged = Vec::new();
        purge_archives(p, &purge, &mut purged)?;
        assert_eq!(names(&purged), ["old"]);
        assert!(!old.archive.unwrap().exists());
        assert_eq!(
            load_retired(p, &idle.name, &idle.lease)?.status,
            Status::Dropped
        );
        assert_eq!(load(p, &back.name)?.status, Status::Active);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn purging_archives_refuses_a_linked_archive_directory() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let [gone] = <[Record; 1]>::try_from(archived(&f, &["gone"])?).unwrap();
        let purge = archives_to_purge(p, 0)?;
        assert_eq!(names(&purge.report()), ["gone"]);

        // The directory of archives is replaced by a link to another that
        // holds a directory named as one a purge sets aside.
        let archives = workspaces(p, false)?.join(ARCHIVES);
        let elsewhere = f.temp.path().join("elsewhere");
        let data = elsewhere.join(format!("{PURGING}data"));
        fs::create_dir_all(&data)?;
        fs::write(data.join("file"), "data")?;
        fs::rename(&archives, f.temp.path().join("moved"))?;
        std::os::unix::fs::symlink(&elsewhere, &archives)?;

        assert!(archives_to_purge(p, 0).is_err());
        let mut purged = Vec::new();
        assert!(purge_archives(p, &purge, &mut purged).is_err());
        assert!(purged.is_empty());
        assert_eq!(fs::read_to_string(data.join("file"))?, "data");
        assert!(record_file(p, &gone)?.exists());
        Ok(())
    }

    #[test]
    fn purging_archives_skips_set_aside_names_that_are_not_directories() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let [kept] = <[Record; 1]>::try_from(archived(&f, &["kept"])?).unwrap();
        let archives = workspaces(p, false)?.join(ARCHIVES);
        let file = archives.join(format!("{PURGING}file"));
        fs::write(&file, "not an archive")?;
        #[cfg(unix)]
        let (link, target) = {
            let target = f.temp.path().join("target");
            fs::create_dir(&target)?;
            fs::write(target.join("file"), "data")?;
            let link = archives.join(format!("{PURGING}link"));
            std::os::unix::fs::symlink(&target, &link)?;
            (link, target)
        };

        // Neither stops this purge nor the next.
        for _ in 0..2 {
            assert!(purge_archived(p, 30, true)?.is_empty());
        }
        assert_eq!(fs::read_to_string(&file)?, "not an archive");
        #[cfg(unix)]
        {
            assert!(fs::symlink_metadata(&link)?.file_type().is_symlink());
            assert_eq!(fs::read_to_string(target.join("file"))?, "data");
        }
        assert!(kept.archive.unwrap().is_dir());
        Ok(())
    }

    #[test]
    fn purging_archives_finishes_an_interrupted_purge_whatever_the_age_given() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let [cut, intact, back] =
            <[Record; 3]>::try_from(archived(&f, &["cut", "intact", "back"])?).unwrap();
        restore(p, &back.name, &back.lease)?;
        let archives = workspaces(p, false)?.join(ARCHIVES);
        let set_aside = |r: &Record| archives.join(format!("{PURGING}{}", r.id));
        // A purge stopped after it set the archive of cut aside, before it
        // removed the record. Directories of the same name stand beside an
        // archive still in place and beside a restored graft.
        fs::rename(cut.archive.as_ref().unwrap(), set_aside(&cut))?;
        fs::create_dir(set_aside(&intact))?;
        fs::create_dir(set_aside(&back))?;

        // Archived moments ago, none is old enough, but the preview names
        // cut, and the purge removes its record with what was set aside.
        assert_eq!(names(&purge_archived(p, 30, false)?), ["cut"]);
        assert_eq!(names(&purge_archived(p, 30, true)?), ["cut"]);
        assert!(!record_file(p, &cut)?.exists());
        assert!(!set_aside(&cut).exists());
        assert!(recoverable(p)?.iter().all(|summary| summary.name != "cut"));

        // A directory named for a graft whose record is still there is
        // kept: without the project lock, a purge of that graft could be
        // setting its archive aside under that name.
        assert!(record_file(p, &intact)?.exists());
        assert!(intact.archive.as_ref().unwrap().is_dir());
        assert!(set_aside(&intact).is_dir());
        assert_eq!(load(p, &back.name)?.status, Status::Active);
        assert!(set_aside(&back).is_dir());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_purge_reports_the_archives_it_deleted_and_keeps_the_rest() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let records = archived(&f, &["first", "second"])?;
        let purge = archives_to_purge(p, 0)?;
        let found = purge.report();
        assert_eq!(found.len(), 2);
        // A plain file holds the name the second archive is set aside under,
        // so setting it aside fails.
        let blocked = records
            .iter()
            .find(|r| r.id == found[1]["id"])
            .unwrap()
            .clone();
        let archives = workspaces(p, false)?.join(ARCHIVES);
        fs::write(archives.join(format!("{PURGING}{}", blocked.id)), "")?;

        let mut purged = Vec::new();
        assert!(purge_archives(p, &purge, &mut purged).is_err());
        assert_eq!(purged, found[..1]);
        assert!(blocked.archive.as_ref().unwrap().is_dir());
        assert!(record_file(p, &blocked)?.exists());
        assert!(restore(p, &blocked.name, &blocked.lease).is_ok());
        Ok(())
    }

    #[test]
    fn an_archived_lease_says_how_to_restore_without_showing_a_lease() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let r = f.expired_at_base("idle")?;
        fs::write(r.path.join("notes"), "work found nowhere else")?;
        {
            let _lock = workspace_lock(p, &r.name)?;
            retire(p, &r.name, &r.lease, Status::Dropped, None, Keep::Archive)?;
        }
        let error = authenticate(p, &r.name, &r.lease).unwrap_err();
        let reported = crate::api::error_json(&error);
        assert_eq!(reported["code"], "graft_archived");
        assert_eq!(reported["details"]["archived_by"], "remove_or_prune");
        assert_eq!(reported["details"]["name_in_use"], false);
        let message = reported["message"].as_str().unwrap_or_default();
        assert!(message.contains("was archived by remove."), "{message}");
        // Prune deletes or slims; it never archives a graft.
        assert!(!message.contains("prune"), "{message}");
        assert!(message.contains("git graft restore idle"), "{message}");
        assert!(!reported.to_string().contains(&r.lease));
        // Another lease, or none, still learns nothing about the archive.
        let stranger = Uuid::new_v4().to_string();
        assert_eq!(
            code(&authenticate(p, &r.name, &stranger).unwrap_err()),
            "not_found"
        );

        // When the name is reused, the hint says to free it first.
        let next = f.expired_at_base("idle")?;
        let reported = crate::api::error_json(&authenticate(p, &r.name, &r.lease).unwrap_err());
        assert_eq!(reported["code"], "graft_archived");
        assert_eq!(reported["details"]["name_in_use"], true);
        assert!(!reported.to_string().contains(&next.lease));
        assert_eq!(
            code(&authenticate(p, &r.name, &stranger).unwrap_err()),
            "lease_mismatch"
        );
        {
            let _lock = workspace_lock(p, &next.name)?;
            retire(
                p,
                &next.name,
                &next.lease,
                Status::Dropped,
                None,
                Keep::Archive,
            )?;
        }
        assert_eq!(restore(p, &r.name, &r.lease)?.status, Status::Active);
        Ok(())
    }

    /// Where a discard of `r` sets its files aside.
    fn aside(p: &Project, r: &Record) -> Result<PathBuf> {
        Ok(archives_dir(p, true)?.join(format!("{DISCARDING}{}", r.id)))
    }

    /// [`Keep::Nothing`] for the graft `name` as it is now.
    fn nothing(p: &Project, name: &str) -> Keep {
        Keep::Nothing {
            seen: load(p, name)
                .and_then(|r| git_state(&r.path))
                .unwrap_or_default(),
        }
    }

    #[test]
    fn a_graft_changed_before_it_was_set_aside_is_archived_instead() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        for (name, change) in [
            (
                "committed",
                &["commit", "-q", "--allow-empty", "-m", "late"][..],
            ),
            ("tagged", &["tag", "late"][..]),
            ("branched", &["branch", "late"][..]),
        ] {
            let r = f.expired_at_base(name)?;
            // What the uniqueness check saw, before a process outside
            // Graft's locks changed the graft.
            let Keep::Nothing { seen } = nothing(p, name) else {
                unreachable!()
            };
            git::bytes(&r.path, change)?;
            let work = tests::work_in(&r.path)?;
            let _lock = workspace_lock(p, name)?;
            let kept = retire(
                p,
                name,
                &r.lease,
                Status::Dropped,
                None,
                Keep::Nothing { seen },
            )?;
            let archive = kept.archive.clone().context(name)?;
            assert_eq!(kept.status, Status::Dropped, "{name}");
            assert!(kept.transition.is_none(), "{name}");
            assert_eq!(tests::work_in(&archive)?, work, "{name}");
            assert!(!aside(p, &kept)?.exists(), "{name}");
            assert!(!r.path.exists(), "{name}");
        }
        // So does a file edited or added while the graft was judged.
        for (name, file) in [("edited", "tracked"), ("added", "new")] {
            let r = f.expired_at_base(name)?;
            let Keep::Nothing { seen } = nothing(p, name) else {
                unreachable!()
            };
            fs::write(r.path.join(file), "late\n")?;
            let _lock = workspace_lock(p, name)?;
            let kept = retire(
                p,
                name,
                &r.lease,
                Status::Dropped,
                None,
                Keep::Nothing { seen },
            )?;
            let archive = kept.archive.clone().context(name)?;
            assert_eq!(fs::read_to_string(archive.join(file))?, "late\n", "{name}");
        }
        // A stash, made while the graft was judged, keeps it too.
        let r = f.expired_at_base("stashed")?;
        let Keep::Nothing { seen } = nothing(p, "stashed") else {
            unreachable!()
        };
        fs::write(r.path.join("tracked"), "edited\n")?;
        git::bytes(&r.path, &["stash", "-q"])?;
        let _lock = workspace_lock(p, "stashed")?;
        let kept = retire(
            p,
            "stashed",
            &r.lease,
            Status::Dropped,
            None,
            Keep::Nothing { seen },
        )?;
        assert!(
            kept.archive
                .is_some_and(|archive| archive.join(".git").is_dir())
        );
        // An unchanged graft is deleted.
        let r = f.expired_at_base("unchanged")?;
        let _lock = workspace_lock(p, "unchanged")?;
        let gone = retire(
            p,
            "unchanged",
            &r.lease,
            Status::Dropped,
            None,
            nothing(p, "unchanged"),
        )?;
        assert_eq!(gone.archive, None);
        Ok(())
    }

    /// Journal the discard of `r` to `status` as `begin_retirement` does,
    /// without resuming it.
    fn journal_discard(p: &Project, r: &mut Record, status: Status) -> Result<()> {
        if !r.status.retired() {
            r.head = Some(git::oid(&r.path, "HEAD")?);
        }
        r.transition = Some(Transition::Discard { status, seen: None });
        persist(p, r)
    }

    #[test]
    fn preflight_refuses_an_occupied_deletion_destination() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let r = f.expired_at_base("occupied")?;
        preflight_retire(p, &r)?;
        // A merge decides only after landing whether to delete the graft,
        // so it is refused before then when it could not.
        fs::create_dir(aside(p, &r)?)?;
        assert!(preflight_retire(p, &r).is_err());
        fs::remove_dir(aside(p, &r)?)?;
        preflight_retire(p, &r)?;
        Ok(())
    }

    #[test]
    fn set_aside_trees_are_deleted_only_when_nothing_can_still_need_them() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let mut live = f.expired_at_base("live")?;
        let archives = archives_dir(p, true)?;
        let tree = |path: &Path| -> Result<()> {
            fs::create_dir_all(path.join("objects"))?;
            Ok(fs::write(path.join("objects").join("pack"), "pack")?)
        };
        // Ignored files a graft set aside are always deleted.
        let ignored = archives.join(format!("{IGNORED}{}", Uuid::new_v4()));
        tree(&ignored)?;
        // A deletion still journaled is finished by its journal, so its
        // files stay until then.
        let _live_lock = workspace_lock(p, &live.name)?;
        journal_discard(p, &mut live, Status::Dropped)?;
        rename_exclusive(&live.path, &aside(p, &live)?)?;
        // A finished deletion leaves only the files it set aside.
        let done = f.expired_at_base("done")?;
        {
            let _lock = workspace_lock(p, &done.name)?;
            retire(
                p,
                &done.name,
                &done.lease,
                Status::Dropped,
                None,
                nothing(p, &done.name),
            )?;
        }
        assert!(aside(p, &done)?.is_dir());
        // A purge set aside the archive of a graft whose record is still
        // there; another's record is already gone.
        let [kept] = <[Record; 1]>::try_from(archived(&f, &["kept"])?).unwrap();
        let held = archives.join(format!("{PURGING}{}", kept.id));
        tree(&held)?;
        let orphan = archives.join(format!("{PURGING}{}", Uuid::new_v4()));
        tree(&orphan)?;
        // A link is never followed, and is not a directory to delete.
        #[cfg(unix)]
        let (link, target) = {
            let target = f.temp.path().join("target");
            tree(&target)?;
            let link = archives.join(format!("{IGNORED}link"));
            std::os::unix::fs::symlink(&target, &link)?;
            (link, target)
        };

        let report = delete_set_aside(p)?;
        assert_eq!(report["directories"], 3, "{report}");
        assert_eq!(report["failed"], json!([]));
        assert!(!ignored.exists() && !aside(p, &done)?.exists() && !orphan.exists());
        assert!(aside(p, &live)?.join(".git").is_dir());
        assert!(held.is_dir() && kept.archive.as_ref().unwrap().is_dir());
        #[cfg(unix)]
        {
            assert!(fs::symlink_metadata(&link)?.file_type().is_symlink());
            assert_eq!(
                fs::read_to_string(target.join("objects").join("pack"))?,
                "pack"
            );
        }

        // Once its journal finishes the deletion, its files go too.
        retire(
            p,
            &live.name,
            &live.lease,
            Status::Dropped,
            None,
            nothing(p, &live.name),
        )?;
        assert_eq!(delete_set_aside(p)?["directories"], 1);
        assert!(!aside(p, &live)?.exists());
        assert_eq!(delete_set_aside(p)?["directories"], 0);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_set_aside_tree_that_cannot_be_deleted_is_reported_and_the_rest_go() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let f = Fixture::new()?;
        let p = &f.project;
        f.expired_at_base("graft")?;
        let archives = archives_dir(p, true)?;
        let stuck = archives.join(format!("{IGNORED}stuck"));
        let sealed = stuck.join("sealed");
        fs::create_dir_all(&sealed)?;
        fs::write(sealed.join("file"), "data")?;
        let other = archives.join(format!("{IGNORED}other"));
        fs::create_dir(&other)?;
        fs::set_permissions(&sealed, fs::Permissions::from_mode(0o500))?;
        let report = delete_set_aside(p);
        fs::set_permissions(&sealed, fs::Permissions::from_mode(0o700))?;
        let report = report?;
        assert_eq!(report["directories"], 1, "{report}");
        let failed = report["failed"].as_array().context("failed")?;
        assert_eq!(failed.len(), 1, "{report}");
        assert_eq!(failed[0]["path"], json!(stuck));
        assert!(failed[0]["error"].as_str().is_some_and(|e| !e.is_empty()));
        assert!(!other.exists() && sealed.join("file").exists());
        // The next run takes it.
        assert_eq!(delete_set_aside(p)?["directories"], 1);
        assert!(!stuck.exists());
        Ok(())
    }

    #[test]
    fn deleted_grafts_expire_with_their_records() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let mut deleted = Vec::new();
        for (name, days) in [("old", 8), ("recent", 1)] {
            let r = f.expired_at_base(name)?;
            {
                let _lock = workspace_lock(p, &r.name)?;
                retire(
                    p,
                    &r.name,
                    &r.lease,
                    Status::Dropped,
                    None,
                    nothing(p, &r.name),
                )?;
            }
            let mut aged = load_retired(p, &r.name, &r.lease)?;
            assert_eq!(aged.archive, None);
            aged.archived = Some(now() - days * 24 * 60 * 60);
            persist(p, &aged)?;
            deleted.push(aged);
        }
        let [old, recent] = <[Record; 2]>::try_from(deleted).unwrap();

        // A preview names the old one, without an archive path.
        let found = purge_archived(p, 7, false)?;
        assert_eq!(names(&found), ["old"]);
        assert_eq!(found[0]["path"], Value::Null);
        assert!(record_file(p, &old)?.exists());

        // Applied, its record is gone and its lease finds nothing.
        let purged = purge_archived(p, 7, true)?;
        assert_eq!(names(&purged), ["old"]);
        assert_eq!(purged[0]["path"], Value::Null);
        assert!(!record_file(p, &old)?.exists());
        assert!(load_retired(p, &old.name, &old.lease).is_err());
        assert!(!aside(p, &old)?.exists());
        // The recent one stays restorable by its record.
        assert!(load_retired(p, &recent.name, &recent.lease).is_ok());
        assert!(purge_archived(p, 7, true)?.is_empty());
        Ok(())
    }

    #[test]
    fn restoring_a_deleted_graft_names_one_rebuild_request() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let r = f.expired_at_base("done")?;
        recorded(p, &r)?;
        {
            let _lock = workspace_lock(p, &r.name)?;
            retire(
                p,
                &r.name,
                &r.lease,
                Status::Dropped,
                None,
                nothing(p, &r.name),
            )?;
        }
        let rebuild = |lease: &str| match restore_locked(p, &r.name, lease, || Ok(()))? {
            Reopen::Rebuild(r) => Ok(r),
            Reopen::Archive(..) => bail!("expected a rebuild"),
        };
        let first = rebuild(&r.lease)?;
        let id = first.rebuilt.clone().context("no rebuild request")?;
        assert_ne!(id, r.lease);
        assert_eq!(rebuild(&r.lease)?.rebuilt, Some(id.clone()));
        assert_eq!(
            load_retired(p, &r.name, &r.lease)?.rebuilt,
            Some(id.clone())
        );

        // A commit the primary no longer has refuses and keeps the record.
        let mut gone = load_retired(p, &r.name, &r.lease)?;
        gone.rebuilt = None;
        gone.head = Some("1".repeat(40));
        persist(p, &gone)?;
        let record = fs::read(record_file(p, &r)?)?;
        let error = restore(p, &r.name, &r.lease).unwrap_err();
        assert_eq!(code(&error), "restore_unavailable");
        assert_eq!(
            crate::api::error_json(&error)["details"]["head"],
            json!("1".repeat(40))
        );
        assert_eq!(fs::read(record_file(p, &r)?)?, record);

        // Once the rebuilt graft is retired too, the old lease refuses.
        let mut done = load_retired(p, &r.name, &r.lease)?;
        done.head = first.head.clone();
        done.rebuilt = Some(id.clone());
        persist(p, &done)?;
        let mut next = f.expired_at_base("done")?;
        next.lease = id;
        persist(p, &next)?;
        // While the rebuilt graft is live, the restore names it again.
        assert!(matches!(
            restore_locked(p, &r.name, &r.lease, || Ok(()))?,
            Reopen::Rebuild(_)
        ));
        {
            let _lock = workspace_lock(p, &next.name)?;
            retire(
                p,
                &next.name,
                &next.lease,
                Status::Dropped,
                None,
                nothing(p, &next.name),
            )?;
        }
        let error = restore(p, &r.name, &r.lease).unwrap_err();
        assert_eq!(code(&error), "already_restored");
        Ok(())
    }

    #[test]
    fn an_unfinished_rebuild_is_retried() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let r = f.expired_at_base("done")?;
        {
            let _lock = workspace_lock(p, &r.name)?;
            retire(
                p,
                &r.name,
                &r.lease,
                Status::Dropped,
                None,
                nothing(p, &r.name),
            )?;
        }
        let mut old = load_retired(p, &r.name, &r.lease)?;
        old.request = json!({"name": "done"});
        persist(p, &old)?;
        let id = restore(p, &r.name, &r.lease)?
            .rebuilt
            .context("no rebuild request")?;
        // The rebuild stopped before its graft was ready.
        let attempt = reserve(p, &r.name, Some(&id), None, Some("agent"), Value::Null)?;
        let open = |p: &Project| -> Result<()> {
            let listed = recoverable(p)?;
            let entry = listed.iter().find(|s| s.id == r.id).context("listed")?;
            assert_eq!((entry.available, entry.restore), (true, Some("rebuild")));
            let reported = crate::api::error_json(&authenticate(p, &r.name, &r.lease).unwrap_err());
            assert_eq!(reported["details"]["name_in_use"], false);
            let message = reported["message"].as_str().unwrap_or_default();
            assert!(message.starts_with("Graft done was removed"), "{message}");
            assert!(message.contains("to rebuild it"), "{message}");
            Ok(())
        };
        open(p)?;
        assert_eq!(restore(p, &r.name, &r.lease)?.rebuilt, Some(id.clone()));
        // A retry that could not archive that attempt leaves it holding the
        // name under another lease; the restore still names the rebuild.
        let mut moved = load(p, &r.name)?;
        assert_eq!(moved.id, attempt.id);
        moved.superseded_by = Some(std::mem::replace(
            &mut moved.lease,
            Uuid::new_v4().to_string(),
        ));
        persist(p, &moved)?;
        open(p)?;
        assert_eq!(restore(p, &r.name, &r.lease)?.rebuilt, Some(id.clone()));

        // The commit check still runs while an unfinished attempt holds it.
        let mut gone = load_retired(p, &r.name, &r.lease)?;
        gone.head = Some("1".repeat(40));
        persist(p, &gone)?;
        let error = restore(p, &r.name, &r.lease).unwrap_err();
        assert_eq!(code(&error), "restore_unavailable");
        Ok(())
    }

    #[test]
    fn a_deleted_graft_whose_name_is_taken_is_not_rebuilt() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let r = f.expired_at_base("done")?;
        {
            let _lock = workspace_lock(p, &r.name)?;
            retire(
                p,
                &r.name,
                &r.lease,
                Status::Dropped,
                None,
                nothing(p, &r.name),
            )?;
        }
        let other = f.expired_at_base("done")?;
        let error = restore(p, &r.name, &r.lease).unwrap_err();
        assert_eq!(code(&error), "already_exists");
        assert_eq!(load_retired(p, &r.name, &r.lease)?.rebuilt, None);
        assert_eq!(load(p, &other.name)?.lease, other.lease);
        Ok(())
    }

    #[test]
    fn deleting_a_graft_sets_it_aside_and_keeps_a_restorable_record() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let r = f.expired_at_base("done")?;
        let head = git::oid(&r.path, "HEAD")?;
        let _lock = workspace_lock(p, &r.name)?;
        let gone = retire(
            p,
            &r.name,
            &r.lease,
            Status::Dropped,
            None,
            nothing(p, &r.name),
        )?;
        assert!(!r.path.exists());
        assert!(
            archives_dir(p, false)?
                .join(format!("{DISCARDING}{}", r.id))
                .is_dir()
        );
        assert_eq!(
            (gone.status, gone.archive.clone(), gone.head.clone()),
            (Status::Dropped, None, Some(head))
        );
        assert!(gone.archived.is_some());
        assert_eq!(gone.transition, None);
        assert_eq!(load_retired(p, &r.name, &r.lease)?.id, r.id);
        let listed = recoverable(p)?;
        assert_eq!(
            (listed[0].available, listed[0].restore),
            (true, Some("rebuild"))
        );
        assert_eq!(listed[0].phase, "dropped");
        let error = authenticate(p, &r.name, &r.lease).unwrap_err();
        assert_eq!(code(&error), "graft_archived");
        let reported = crate::api::error_json(&error);
        assert_eq!(reported["details"]["files"], "deleted");
        let message = reported["message"].as_str().unwrap_or_default();
        assert!(
            message.contains("was removed and its files were deleted")
                && message.contains("git graft restore done --lease <this lease>")
                && message.contains("rebuild it from its last commit"),
            "{message}"
        );
        assert!(!reported.to_string().contains(&r.lease));
        // A replay returns the same record and changes nothing.
        let record = fs::read(record_file(p, &r)?)?;
        assert_eq!(
            retire(
                p,
                &r.name,
                &r.lease,
                Status::Dropped,
                None,
                nothing(p, &r.name)
            )?
            .id,
            r.id
        );
        assert_eq!(fs::read(record_file(p, &r)?)?, record);
        // An archived graft says so, and is restored from its archive.
        let kept = f.expired_at_base("kept")?;
        {
            let _lock = workspace_lock(p, &kept.name)?;
            retire(
                p,
                &kept.name,
                &kept.lease,
                Status::Dropped,
                None,
                Keep::Archive,
            )?;
        }
        let listed = recoverable(p)?;
        let kept_summary = listed.iter().find(|s| s.id == kept.id).context("kept")?;
        assert_eq!(
            (kept_summary.available, kept_summary.restore),
            (true, Some("archive"))
        );
        let reported =
            crate::api::error_json(&authenticate(p, &kept.name, &kept.lease).unwrap_err());
        assert_eq!(reported["details"]["files"], "archived");

        // A restore that named a rebuild but built nothing can be retried.
        let mut rebuilt = load_retired(p, &r.name, &r.lease)?;
        rebuilt.rebuilt = Some(Uuid::new_v4().to_string());
        persist(p, &rebuilt)?;
        let listed = recoverable(p)?;
        let open = listed.iter().find(|s| s.id == r.id).context("open")?;
        assert_eq!((open.available, open.restore), (true, Some("rebuild")));
        let reported = crate::api::error_json(&authenticate(p, &r.name, &r.lease).unwrap_err());
        let message = reported["message"].as_str().unwrap_or_default();
        assert!(message.contains("to rebuild it"), "{message}");

        // Once the rebuilt graft exists, the old lease points to it.
        drop(_lock);
        let mut next = f.expired_at_base(&r.name)?;
        next.lease = rebuilt.rebuilt.clone().context("rebuilt")?;
        persist(p, &next)?;
        let listed = recoverable(p)?;
        let done = listed.iter().find(|s| s.id == r.id).context("done")?;
        assert_eq!((done.available, done.restore), (false, None));
        let reported = crate::api::error_json(&authenticate(p, &r.name, &r.lease).unwrap_err());
        let message = reported["message"].as_str().unwrap_or_default();
        assert!(
            message.contains("was already restored; use the lease that restore returned"),
            "{message}"
        );
        assert!(
            !reported
                .to_string()
                .contains(rebuilt.rebuilt.as_deref().unwrap_or_default())
        );
        Ok(())
    }

    #[test]
    fn an_interrupted_deletion_is_finished_by_a_retry() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;

        // Stopped after the rename: the retry finalizes the record.
        let mut cut = f.expired_at_base("cut")?;
        let head = git::oid(&cut.path, "HEAD")?;
        let _lock = workspace_lock(p, &cut.name)?;
        journal_discard(p, &mut cut, Status::Dropped)?;
        assert_eq!(cut.retiring_to(), Some(Status::Dropped));
        assert_eq!(list(p)?[0].phase, "retiring");
        rename_exclusive(&cut.path, &aside(p, &cut)?)?;
        // A shell left in the set-aside graft is routed to its project.
        let found = discover(&aside(p, &cut)?)?.context("set-aside graft")?;
        assert_eq!((found.id, found.project), (cut.id.clone(), p.repo.clone()));
        let done = retire(
            p,
            &cut.name,
            &cut.lease,
            Status::Dropped,
            None,
            Keep::Archive,
        )?;
        assert_eq!(
            (done.status, done.archive.clone(), done.head.clone()),
            (Status::Dropped, None, Some(head))
        );
        assert!(done.archived.is_some() && done.transition.is_none());
        assert!(aside(p, &cut)?.join(".git").is_dir());

        // Stopped before the rename: the retry sets the graft aside.
        let mut early = f.expired_at_base("early")?;
        let _lock = workspace_lock(p, &early.name)?;
        journal_discard(p, &mut early, Status::Dropped)?;
        retire(
            p,
            &early.name,
            &early.lease,
            Status::Dropped,
            None,
            Keep::Archive,
        )?;
        assert!(!early.path.exists() && aside(p, &early)?.is_dir());

        // The files are already gone: the retry finalizes the record.
        let mut vanished = f.expired_at_base("vanished")?;
        let _lock = workspace_lock(p, &vanished.name)?;
        journal_discard(p, &mut vanished, Status::Dropped)?;
        fs::remove_dir_all(&vanished.path)?;
        let done = retire(
            p,
            &vanished.name,
            &vanished.lease,
            Status::Dropped,
            None,
            Keep::Archive,
        )?;
        assert_eq!((done.status, done.archive), (Status::Dropped, None));

        // A journal whose source was replaced by another directory is refused
        // and leaves that directory, and the graft moved away, in place.
        let mut replaced = f.expired_at_base("replaced")?;
        let _lock = workspace_lock(p, &replaced.name)?;
        journal_discard(p, &mut replaced, Status::Dropped)?;
        let moved = f.temp.path().join("moved-away");
        rename_exclusive(&replaced.path, &moved)?;
        fs::create_dir(&replaced.path)?;
        fs::write(replaced.path.join("foreign"), "foreign contents")?;
        assert!(
            retire(
                p,
                &replaced.name,
                &replaced.lease,
                Status::Dropped,
                None,
                nothing(p, &replaced.name)
            )
            .is_err()
        );
        assert_eq!(
            fs::read_to_string(replaced.path.join("foreign"))?,
            "foreign contents"
        );
        assert!(moved.join(".git").is_dir() && !aside(p, &replaced)?.exists());
        assert_eq!(
            load(p, &replaced.name)?.retiring_to(),
            Some(Status::Dropped)
        );

        // A discard of an archive finishes the same way and keeps its age.
        let old = f.expired_at_base("old")?;
        let old_head = git::oid(&old.path, "HEAD")?;
        let _lock = workspace_lock(p, &old.name)?;
        let mut old = retire(
            p,
            &old.name,
            &old.lease,
            Status::Dropped,
            None,
            Keep::Archive,
        )?;
        let archive = old.archive.clone().context("missing archive")?;
        old.archived = Some(1);
        journal_discard(p, &mut old, Status::Dropped)?;
        let done = retire(
            p,
            &old.name,
            &old.lease,
            Status::Dropped,
            None,
            Keep::Archive,
        )?;
        assert_eq!(
            (done.status, done.archive, done.archived, done.transition),
            (Status::Dropped, None, Some(1), None)
        );
        assert_eq!(done.head, Some(old_head));
        assert!(!archive.exists() && aside(p, &old)?.join(".git").is_dir());
        Ok(())
    }

    #[test]
    fn restoring_an_archive_being_deleted_finishes_the_deletion_and_rebuilds() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let r = f.expired_at_base("old")?;
        recorded(p, &r)?;
        let head = git::oid(&r.path, "HEAD")?;
        let mut old = {
            let _lock = workspace_lock(p, &r.name)?;
            retire(p, &r.name, &r.lease, Status::Dropped, None, Keep::Archive)?
        };
        let archive = old.archive.clone().context("missing archive")?;
        journal_discard(p, &mut old, Status::Dropped)?;
        let rebuilt = restore(p, &r.name, &r.lease)?.rebuilt;
        assert!(rebuilt.is_some());
        assert!(!r.path.exists() && !archive.exists());
        assert!(aside(p, &r)?.join(".git").is_dir());
        let done = load_retired(p, &r.name, &r.lease)?;
        assert_eq!(
            (done.status, done.archive, done.transition, done.head),
            (Status::Dropped, None, None, Some(head))
        );
        // A second attempt names the same rebuild and changes nothing.
        let record = fs::read(record_file(p, &r)?)?;
        assert_eq!(restore(p, &r.name, &r.lease)?.rebuilt, rebuilt);
        assert_eq!(fs::read(record_file(p, &r)?)?, record);
        Ok(())
    }

    #[test]
    fn a_deleted_merged_archive_is_rebuilt_from_the_merged_tip() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let mut r = f.expired_at_base("merged")?;
        let tip = git::oid(&r.path, "HEAD")?;
        r.plan = Some(Plan {
            target: "main".into(),
            old: tip.clone(),
            new: tip.clone(),
            tip: tip.clone(),
        });
        save(p, &r)?;
        let _lock = workspace_lock(p, &r.name)?;
        let mut merged = retire(p, &r.name, &r.lease, Status::Landed, None, Keep::Archive)?;
        assert!(merged.archive.is_some() && merged.head.is_none());
        // While the archive is being deleted, the graft reads as deleted.
        journal_discard(p, &mut merged, Status::Landed)?;
        let reported = crate::api::error_json(&authenticate(p, &r.name, &r.lease).unwrap_err());
        assert_eq!(reported["details"]["files"], "deleted");
        let message = reported["message"].as_str().unwrap_or_default();
        assert!(
            message.contains("was merged and its files were deleted"),
            "{message}"
        );
        let done = retire(p, &r.name, &r.lease, Status::Landed, None, Keep::Archive)?;
        assert_eq!(
            (done.status, done.archive, done.head),
            (Status::Landed, None, Some(tip))
        );
        let listed = recoverable(p)?;
        let summary = listed.iter().find(|s| s.id == r.id).context("merged")?;
        assert_eq!(
            (summary.available, summary.restore),
            (true, Some("rebuild"))
        );
        Ok(())
    }

    #[test]
    fn a_locked_graft_is_never_deleted() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let r = f.expired_at_base("held")?;
        fs::write(r.path.join("draft"), "unsaved\n")?;
        lock(p, &r.name, &r.lease, Some("keep"))?;
        let before = work_in(&r.path)?;
        let _lock = workspace_lock(p, &r.name)?;
        let refused = retire(
            p,
            &r.name,
            &r.lease,
            Status::Dropped,
            None,
            nothing(p, &r.name),
        );
        assert_eq!(code(&refused.unwrap_err()), "workspace_locked");
        assert_eq!(work_in(&r.path)?, before);
        assert_eq!(fs::read_to_string(r.path.join("draft"))?, "unsaved\n");
        assert!(!aside(p, &r)?.exists());
        let kept = load(p, &r.name)?;
        assert_eq!((kept.status, kept.transition), (Status::Active, None));
        Ok(())
    }

    #[test]
    fn malformed_discard_journals_are_refused() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let r = f.expired_at_base("odd")?;
        let record = record_file(p, &r)?;
        let original: Value = serde_json::from_slice(&fs::read(&record)?)?;
        let archive = json!(p.root.join(ARCHIVES).join(&r.id));
        let lease = json!(Uuid::new_v4().to_string());
        for (status, transition, archive, extra) in [
            // Not to a retired status.
            (
                "active",
                json!({"action":"discard","status":"active"}),
                Value::Null,
                json!({}),
            ),
            // An active graft being discarded has no archive yet.
            (
                "active",
                json!({"action":"discard","status":"dropped"}),
                archive.clone(),
                json!({}),
            ),
            // Landed needs a merge plan.
            (
                "active",
                json!({"action":"discard","status":"landed"}),
                Value::Null,
                json!({}),
            ),
            // An archive is discarded to the status it already has.
            (
                "dropped",
                json!({"action":"discard","status":"landed"}),
                archive.clone(),
                json!({}),
            ),
            // A retired graft being discarded still has its archive.
            (
                "dropped",
                json!({"action":"discard","status":"dropped"}),
                Value::Null,
                json!({}),
            ),
            // A locked graft is never discarded.
            (
                "active",
                json!({"action":"discard","status":"dropped"}),
                Value::Null,
                json!({"locked":"keep"}),
            ),
            // Only a deleted graft is rebuilt.
            (
                "dropped",
                Value::Null,
                archive.clone(),
                json!({"rebuilt": lease}),
            ),
            (
                "active",
                Value::Null,
                Value::Null,
                json!({"rebuilt": lease}),
            ),
            // A restore needs an archive to restore from.
            (
                "dropped",
                json!({"action":"restore","lease": lease,"port": r.port}),
                Value::Null,
                json!({}),
            ),
            // HEAD is a commit ID.
            ("dropped", Value::Null, Value::Null, json!({"head":"main"})),
        ] {
            let mut malformed = original.clone();
            malformed["status"] = json!(status);
            malformed["transition"] = transition.clone();
            malformed["archive"] = archive;
            for (key, value) in extra.as_object().context("extra")? {
                malformed[key] = value.clone();
            }
            atomic(&record, &serde_json::to_vec(&malformed)?)?;
            assert!(
                read_record(&record_directory(p, false)?, &r.id).is_err(),
                "{status} {transition}"
            );
        }
        // A deleted graft's record, without an archive, is valid.
        let mut deleted = original.clone();
        deleted["status"] = json!("dropped");
        deleted["archive"] = Value::Null;
        deleted["head"] = json!(git::oid(&r.path, "HEAD")?);
        deleted["rebuilt"] = lease;
        atomic(&record, &serde_json::to_vec(&deleted)?)?;
        read_record(&record_directory(p, false)?, &r.id)?;
        Ok(())
    }

    /// A reboot can renumber the device under Graft's state (APFS does).
    /// Markers and records Graft 0.1.0 wrote, with that device number, and
    /// those the build before this one wrote, with birth times, keep
    /// verifying on every path and are rewritten in the current form: no
    /// birth time and, on macOS, the volume UUID. A copied or replaced
    /// directory is still refused.
    #[cfg(unix)]
    #[test]
    fn identities_survive_a_renumbered_device() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let r = f.workspace("agent")?;
        let namespace = state_dir(p, false)?;
        let marker = namespace.join(CACHE_OWNER);
        let record = record_file(p, &r)?;
        let read = |path: &Path| -> Result<Value> { Ok(serde_json::from_slice(&fs::read(path)?)?) };
        let current = |id: &Value| {
            id.get("created").is_none()
                && id.get("volume_uuid").is_some() == cfg!(target_os = "macos")
        };
        // Rewrite in place, keeping each file's inode and mode.
        let write = |path: &Path, value: &Value| fs::write(path, serde_json::to_vec(value)?);
        let born = serde_json::json!({"secs_since_epoch": 1_577_836_800, "nanos_since_epoch": 5});
        // `None` keeps the current form; otherwise drop the volume UUID and
        // write the birth time, if any, as an earlier build did.
        let renumber = |id: &mut Value, legacy: Option<Option<&Value>>| {
            id["volume"] = (id["volume"].as_u64().unwrap() + 1).into();
            if let Some(created) = legacy {
                let id = id.as_object_mut().unwrap();
                id.remove("volume_uuid");
                if let Some(created) = created {
                    id.insert("created".into(), created.clone());
                }
            }
        };
        assert!(current(&read(&marker)?["directory"]));
        let as_released = |legacy: Option<Option<&Value>>| -> Result<()> {
            let mut owner = read(&marker)?;
            renumber(&mut owner["directory"], legacy);
            write(&marker, &owner)?;
            let mut stored = read(&record)?;
            renumber(&mut stored["identity"]["workspace"], legacy);
            renumber(&mut stored["identity"]["git"], legacy);
            write(&record, &stored)?;
            Ok(())
        };

        // Graft 0.1.0 wrote no birth time; the build before this one did.
        for created in [None, Some(&born)] {
            let earlier = created.is_some() || cfg!(target_os = "macos");
            as_released(Some(created))?;
            // Discovery verifies the old record without rewriting it.
            assert_eq!(discover(&r.path)?.context("graft missing")?.id, r.id);
            assert!(current(&read(&marker)?["directory"]));
            assert_eq!(current(&read(&record)?["identity"]["workspace"]), !earlier);
            // A command reading the registry rewrites it.
            let loaded = load(p, &r.name)?;
            verify(p, &loaded)?;
            let stored = read(&record)?;
            assert!(
                current(&stored["identity"]["workspace"]) && current(&stored["identity"]["git"])
            );
        }
        // A record a held graft lock protects is left for a later command.
        as_released(Some(Some(&born)))?;
        {
            let _held = workspace_lock(p, &r.name)?;
            verify(p, &load(p, &r.name)?)?;
            assert!(!current(&read(&record)?["identity"]["workspace"]));
        }
        verify(p, &load(p, &r.name)?)?;
        assert!(current(&read(&record)?["identity"]["git"]));
        // The device number alone is never compared.
        as_released(None)?;
        verify(p, &load(p, &r.name)?)?;
        assert_eq!(discover(&r.path)?.context("graft missing")?.id, r.id);

        // A stored birth time is ignored; another inode is another directory.
        let original = read(&record)?;
        let mut stored = original.clone();
        stored["identity"]["workspace"]["created"] = born.clone();
        write(&record, &stored)?;
        verify(p, &read_record(&record_directory(p, false)?, &r.id)?)?;
        assert_eq!(discover(&r.path)?.context("graft missing")?.id, r.id);
        let mut stored = original.clone();
        let id = &mut stored["identity"]["workspace"];
        id["file"] = (id["file"].as_u64().unwrap() + 1).into();
        write(&record, &stored)?;
        assert!(verify(p, &load(p, &r.name)?).is_err());
        assert!(discover(&r.path).is_err());
        write(&record, &original)?;
        verify(p, &load(p, &r.name)?)?;
        // A copied namespace, even with a marker in an old form, is refused.
        let copy = p.state.join("copied-namespace");
        dir(&copy)?;
        let mut owner = read(&marker)?;
        renumber(&mut owner["directory"], Some(None));
        crate::registry::atomic(&copy.join(CACHE_OWNER), &serde_json::to_vec(&owner)?)?;
        assert!(marked_dir(&copy, p.id(), false).is_err());
        let mut foreign = owner.clone();
        foreign["project_id"] = Uuid::new_v4().to_string().into();
        write(&marker, &foreign)?;
        assert!(state_dir(p, false).is_err());
        Ok(())
    }

    /// A graft directory replaced after a command first reads it, before it
    /// takes the graft lock to rewrite the record, is not recorded.
    #[cfg(unix)]
    #[test]
    fn identity_upgrades_read_the_directories_again_under_the_graft_lock() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let r = f.workspace("agent")?;
        let record = record_file(p, &r)?;
        let read = |path: &Path| -> Result<Value> { Ok(serde_json::from_slice(&fs::read(path)?)?) };
        // The record as the build before this one wrote it.
        let mut stored = read(&record)?;
        let born = serde_json::json!({"secs_since_epoch": 1, "nanos_since_epoch": 0});
        for side in ["workspace", "git"] {
            stored["identity"][side]["created"] = born.clone();
        }
        fs::write(&record, serde_json::to_vec(&stored)?)?;
        let moved = r.path.with_file_name("moved-away");
        let (path, away) = (r.path.clone(), moved.clone());
        BEFORE_UPGRADE_LOCK.set(Some(Box::new(move || {
            fs::rename(&path, &away).unwrap();
            fs::create_dir_all(path.join(".git")).unwrap();
        })));
        let _ = load(p, &r.name);
        assert_eq!(read(&record)?, stored);
        // Once the graft is back, the next command rewrites the record.
        fs::remove_dir_all(&r.path)?;
        fs::rename(&moved, &r.path)?;
        verify(p, &load(p, &r.name)?)?;
        assert!(
            read(&record)?["identity"]["workspace"]
                .get("created")
                .is_none()
        );
        Ok(())
    }

    /// Setting a directory's modification time before its birth time moves
    /// the birth time on macOS, as `touch -t`, `rsync -a`, `cp -a` and `tar`
    /// can. The directory is the same one, so it still verifies.
    #[cfg(unix)]
    #[test]
    fn identities_survive_times_set_into_the_past() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let r = f.workspace("agent")?;
        let namespace = state_dir(p, false)?;
        let past =
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_577_836_800);
        for path in [&namespace, &r.path, &r.path.join(".git")] {
            fs::File::open(path)?.set_modified(past)?;
        }
        state_dir(p, false)?;
        verify(p, &load(p, &r.name)?)?;
        assert_eq!(discover(&r.path)?.context("graft missing")?.id, r.id);
        Ok(())
    }

    /// On macOS a stored identity names its volume by UUID, which survives a
    /// reboot. A directory with the same inode on another volume is refused.
    #[cfg(target_os = "macos")]
    #[test]
    fn identities_on_another_volume_are_refused() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let r = f.workspace("agent")?;
        let marker = state_dir(p, false)?.join(CACHE_OWNER);
        let record = record_file(p, &r)?;
        let read = |path: &Path| -> Result<Value> { Ok(serde_json::from_slice(&fs::read(path)?)?) };
        let write = |path: &Path, value: &Value| fs::write(path, serde_json::to_vec(value)?);
        let other = Value::from(Uuid::new_v4().to_string());
        let original = read(&record)?;
        for side in ["workspace", "git"] {
            let mut stored = original.clone();
            stored["identity"][side]["volume_uuid"] = other.clone();
            write(&record, &stored)?;
            assert!(verify(p, &load(p, &r.name)?).is_err(), "{side}");
            assert!(discover(&r.path).is_err(), "{side}");
        }
        write(&record, &original)?;
        verify(p, &load(p, &r.name)?)?;
        let mut owner = read(&marker)?;
        owner["directory"]["volume_uuid"] = other;
        write(&marker, &owner)?;
        assert!(state_dir(p, false).is_err());
        Ok(())
    }

    #[test]
    fn verifies_identity_and_repairs_a_manually_moved_repository() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let r = f.workspace("agent")?;
        let manual = dunce::canonicalize(f.temp.path())?.join("manual checkout");
        rename_exclusive(&r.path, &manual)?;

        // Even a replacement carrying a copied marker cannot claim the lease.
        fs::create_dir(&r.path)?;
        fs::create_dir(r.path.join(".git"))?;
        fs::copy(
            manual.join(".git").join(MARKER),
            r.path.join(".git").join(MARKER),
        )?;
        fs::write(r.path.join("foreign"), "untouched")?;
        assert!(verify(p, &r).is_err());
        assert!(discover(&r.path).is_err());
        assert!(discover(&manual).is_err());
        let repaired = repair(p, &r.name, &r.lease, &manual)?;
        verify(p, &repaired)?;
        let found = discover(&manual)?.context("graft location missing")?;
        assert_eq!(found.project, p.repo);
        assert_eq!(found.name, r.name);
        assert_eq!(found.id, r.id);
        assert_eq!(fs::read_to_string(r.path.join("foreign"))?, "untouched");
        let head = repaired.path.join(".git/HEAD");
        let original = fs::read(&head)?;
        for corrupt in [
            "corrupt HEAD\n".into(),
            "ref: refs/heads/has..dots\n".into(),
            "ref: refs/heads/branch.lock\n".into(),
            "ref: refs/heads/agent\n\n".into(),
            format!("{}\n", "f".repeat(64)),
        ] {
            fs::write(&head, corrupt)?;
            assert!(verify(p, &repaired).is_err());
        }
        fs::write(&head, original)?;
        let marker_path = repaired.path.join(".git").join(MARKER);
        let original = fs::read(&marker_path)?;
        let mut changed: Marker = serde_json::from_slice(&original)?;
        changed.project = repaired.path.clone();
        fs::write(&marker_path, serde_json::to_vec(&changed)?)?;
        assert!(discover(&repaired.path).is_err());
        fs::write(marker_path, original)?;
        let common = repaired.path.join(".git/commondir");
        fs::write(&common, p.common.to_str().context("invalid fixture path")?)?;
        assert!(verify(p, &repaired).is_err());
        fs::remove_file(common)?;
        git::bytes(
            &repaired.path,
            &["config", "core.worktree", git::path_str(&p.repo)?],
        )?;
        assert!(verify(p, &repaired).is_err());
        git::bytes(&repaired.path, &["config", "--unset", "core.worktree"])?;
        #[cfg(unix)]
        {
            let refs = repaired.path.join(".git/refs");
            let original = refs.with_file_name("refs-saved");
            rename_exclusive(&refs, &original)?;
            std::os::unix::fs::symlink(p.common.join("refs"), &refs)?;
            assert!(verify(p, &repaired).is_err());
            fs::remove_file(&refs)?;
            rename_exclusive(&original, &refs)?;
        }

        let moved = manual.with_file_name("explicit checkout");
        lock(p, &r.name, &r.lease, Some("in use"))?;
        assert!(move_workspace(p, &r.name, &r.lease, &moved).is_err());
        assert!(preflight_retire(p, &load(p, &r.name)?).is_err());
        unlock(p, &r.name, &r.lease)?;
        assert_eq!(move_workspace(p, &r.name, &r.lease, &moved)?.path, moved);
        assert_eq!(move_workspace(p, &r.name, &r.lease, &moved)?.path, moved);
        assert!(!p.common.join("worktrees").exists());
        Ok(())
    }

    #[test]
    fn interrupted_rename_preserves_git_and_rotates_lease_once() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let mut r = f.workspace("agent")?;
        let old_lease = r.lease.clone();
        fs::write(r.path.join("tracked"), "base")?;
        git::bytes(&r.path, &["add", "tracked"])?;
        git::bytes(&r.path, &["commit", "-qm", "base"])?;
        let base = git::oid(&r.path, "HEAD")?;
        fs::write(r.path.join("tracked"), "saved edit")?;
        git::bytes(&r.path, &["stash", "push", "-q"])?;
        let stash = git::oid(&r.path, "refs/stash")?;
        fs::write(r.path.join("tracked"), "staged edit")?;
        git::bytes(&r.path, &["add", "tracked"])?;
        fs::write(r.path.join("tracked"), "unstaged edit")?;
        fs::create_dir_all(r.path.join(".git/info"))?;
        fs::write(r.path.join(".git/info/exclude"), "ignored\n")?;
        fs::write(r.path.join("ignored"), "private output")?;
        git::bytes(&r.path, &["tag", "private"])?;
        r.plan = Some(Plan {
            target: "main".into(),
            old: base.clone(),
            new: base.clone(),
            tip: base,
        });
        save(p, &r)?;

        // Crash after a successful rename but before committing retirement.
        let (archive, from) = retirement_destination(p, &r)?;
        r.archive = Some(archive.clone());
        r.transition = Some(Transition::Retire {
            status: Status::Landed,
            from,
        });
        persist(p, &r)?;
        rename_exclusive(&r.path, &archive)?;
        let retired = {
            let _lock = workspace_lock(p, &r.name)?;
            retire(p, &r.name, &old_lease, Status::Landed, None, Keep::Archive)?
        };
        assert_eq!(retired.status, Status::Landed);
        assert_eq!(git::oid(&archive, "refs/stash")?, stash);
        assert!(git::symbolic_ref(&archive, "HEAD")?.is_some());

        fs::create_dir(&r.path)?;
        fs::write(r.path.join("foreign"), "leave this")?;
        assert!(restore(p, &r.name, &old_lease).is_err());
        assert_eq!(fs::read_to_string(r.path.join("foreign"))?, "leave this");
        rename_exclusive(&r.path, &r.path.with_file_name("foreign"))?;

        // And crash after restoring the checkout but before writing its new lease.
        let mut retired = retired;
        let new_lease = Uuid::new_v4().to_string();
        retired.transition = Some(Transition::Restore {
            lease: new_lease.clone(),
            port: r.port,
        });
        persist(p, &retired)?;
        rename_exclusive(&archive, &r.path)?;
        assert_eq!(restore(p, &r.name, &old_lease)?.lease, new_lease);
        assert_eq!(restore(p, &r.name, &old_lease)?.lease, new_lease);
        assert!(authenticate(p, &r.name, &old_lease).is_err());
        assert_eq!(authenticate(p, &r.name, &new_lease)?.id, r.id);
        assert!(load_retired(p, &r.name, &old_lease)?.plan.is_some());
        assert_eq!(git::oid(&r.path, "refs/stash")?, stash);
        assert_eq!(git::text(&r.path, &["show", ":tracked"])?, "staged edit");
        assert_eq!(fs::read_to_string(r.path.join("tracked"))?, "unstaged edit");
        assert_eq!(
            fs::read_to_string(r.path.join("ignored"))?,
            "private output"
        );

        {
            let _lock = workspace_lock(p, &r.name)?;
            retire(p, &r.name, &new_lease, Status::Dropped, None, Keep::Archive)?;
        }
        let replacement = f.workspace(&r.name)?;
        assert_ne!(replacement.id, r.id);
        assert!(restore(p, &r.name, &old_lease).is_err());
        assert!(restore(p, &r.name, &new_lease).is_err());
        assert!(load_retired(p, &r.name, &old_lease)?.plan.is_some());
        let rows = serde_json::to_string(&recoverable(p)?)?;
        assert!(!rows.contains(&old_lease) && !rows.contains(&new_lease));
        assert!(!p.common.join("worktrees").exists());
        Ok(())
    }

    #[test]
    fn prune_runs_the_pre_archive_hook_only_where_it_can_matter() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let clean = f.expired_at_base("clean")?;
        let littered = f.expired_at_base("littered")?;
        let refused = f.expired_at_base("refused")?;
        let worked = f.expired_at_base("worked")?;
        fs::write(littered.path.join("made-by-setup"), "remove me")?;
        git::bytes(
            &worked.path,
            &["commit", "-q", "--allow-empty", "-m", "work"],
        )?;
        let entry = |status: &str| json!({"event": "pre-archive", "status": status});
        let mut called = Vec::new();
        let mut hook = |r: &Record| -> Result<Vec<Value>> {
            called.push(r.name.clone());
            if r.name == "refused" {
                return Ok(vec![entry("ok"), entry("failed")]);
            }
            // The hook removes what the project's setup left in the graft.
            let _ = fs::remove_file(r.path.join("made-by-setup"));
            Ok(vec![entry("ok")])
        };
        let reasons = |entries: &[Summary]| -> Vec<(String, &'static str, usize)> {
            let mut reasons: Vec<_> = entries
                .iter()
                .map(|e| (e.name.clone(), e.reason.unwrap_or_default(), e.hooks.len()))
                .collect();
            reasons.sort();
            reasons
        };
        let own = |name: &str, reason: &'static str, hooks: usize| (name.to_owned(), reason, hooks);

        // A preview checks the grafts as they are and runs no hook.
        assert_eq!(
            reasons(&prune_with(p, false, None, &mut hook)?),
            [
                own("clean", "eligible", 0),
                own("littered", "dirty", 0),
                own("refused", "eligible", 0),
                own("worked", "changed", 0),
            ]
        );
        let before = work_in(&refused.path)?;
        let applied = prune_with(p, true, None, &mut hook)?;
        assert_eq!(
            reasons(&applied),
            [
                own("clean", "deleted", 1),
                own("littered", "deleted", 1),
                own("refused", "hook_failed", 2),
                own("worked", "changed", 0),
            ]
        );
        called.sort();
        assert_eq!(called, ["clean", "littered", "refused"]);
        assert_eq!(work_in(&refused.path)?, before);
        assert_eq!(load(p, "refused")?.status, Status::Active);
        assert_eq!(load(p, "worked")?.status, Status::Active);
        assert!(!clean.path.exists() && !littered.path.exists());

        // Prune stops at once when the project lock could not be taken again.
        let again = f.expired_at_base("again")?;
        let stopped = prune_with(p, true, None, &mut |_: &Record| {
            Err(anyhow::anyhow!("lock failed").context(super::super::hook::Unlocked))
        });
        assert!(stopped.is_err_and(|error| error.is::<super::super::hook::Unlocked>()));
        assert_eq!(load(p, &again.name)?.status, Status::Active);
        Ok(())
    }

    #[test]
    fn prune_runs_no_pre_archive_hook_for_tracked_changes_or_commits() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let mixed = f.expired_at_base("mixed")?;
        let edited = f.expired_at_base("edited")?;
        let staged = f.expired_at_base("staged")?;
        let busy = f.expired_at_base("busy")?;
        let littered = f.expired_at_base("littered")?;
        git::bytes(
            &mixed.path,
            &["commit", "-q", "--allow-empty", "-m", "work"],
        )?;
        for r in [&mixed, &edited, &staged] {
            fs::write(r.path.join("tracked"), "edited\n")?;
        }
        git::bytes(&staged.path, &["add", "tracked"])?;
        // An operation in progress is not the hook's to finish either.
        fs::write(
            busy.path.join(".git/MERGE_HEAD"),
            git::oid(&busy.path, "HEAD")? + "\n",
        )?;
        fs::write(busy.path.join("made-by-setup"), "remove me")?;
        fs::write(littered.path.join("made-by-setup"), "remove me")?;
        let before: Vec<_> = [&mixed, &edited, &staged, &busy]
            .iter()
            .map(|r| work_in(&r.path))
            .collect::<Result<_>>()?;
        let mut called = Vec::new();
        let mut hook = |r: &Record| -> Result<Vec<Value>> {
            called.push(r.name.clone());
            let _ = fs::remove_file(r.path.join("made-by-setup"));
            Ok(vec![json!({"event": "pre-archive", "status": "ok"})])
        };
        let mut reasons: Vec<_> = prune_with(p, true, None, &mut hook)?
            .into_iter()
            .map(|e| (e.name, e.reason.unwrap_or_default(), e.hooks.len()))
            .collect();
        reasons.sort();
        let own = |name: &str, reason: &'static str, hooks: usize| (name.to_owned(), reason, hooks);
        assert_eq!(
            reasons,
            [
                own("busy", "dirty", 0),
                own("edited", "dirty", 0),
                own("littered", "deleted", 1),
                own("mixed", "dirty", 0),
                own("staged", "dirty", 0),
            ]
        );
        assert_eq!(called, ["littered"]);
        for (r, before) in [&mixed, &edited, &staged, &busy].iter().zip(before) {
            assert_eq!(work_in(&r.path)?, before, "{}", r.name);
            assert_eq!(load(p, &r.name)?.status, Status::Active);
        }
        Ok(())
    }

    #[test]
    fn prune_preview_and_apply_preserve_dirty_and_replaced_paths() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let mut clean = f.workspace("clean")?;
        let mut dirty = f.workspace("dirty")?;
        let mut replaced = f.workspace("replaced")?;
        for r in [&mut clean, &mut dirty, &mut replaced] {
            r.heartbeat = 0;
            persist(p, r)?;
        }
        fs::write(dirty.path.join("private"), "contents")?;
        rename_exclusive(&replaced.path, &replaced.path.with_file_name("elsewhere"))?;
        fs::create_dir(&replaced.path)?;
        fs::write(replaced.path.join("foreign"), "contents")?;

        let preview = prune(p, false)?;
        assert_eq!(
            preview.iter().map(|r| r.reason).collect::<Vec<_>>(),
            [Some("eligible"), Some("dirty"), Some("missing_or_replaced")]
        );
        assert!(clean.path.exists());
        assert!(!workspaces(p, false)?.join(ARCHIVES).exists());
        let applied = prune(p, true)?;
        assert_eq!(applied[0].reason, Some("deleted"));
        assert!(!clean.path.exists());
        assert!(dirty.path.join("private").exists() && replaced.path.join("foreign").exists());
        let deleted = load_retired(p, &clean.name, &clean.lease)?;
        assert_eq!((deleted.status, deleted.archive), (Status::Dropped, None));
        Ok(())
    }

    #[test]
    fn pending_retry_and_explicit_archive_retain_partial_data() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let lease = Uuid::new_v4().to_string();
        let request = json!({"request_id":lease,"name":"pending"});
        let reserve_again = |branch: &str, request: Value| {
            reserve(p, "pending", Some(&lease), None, Some(branch), request)
        };
        let first = reserve_again("agent", request.clone())?;
        assert_eq!(first.status, Status::Pending);
        let marked = fs::read(first.path.join(".git/index.lock"))?;
        assert_eq!(marked, crate::storage::CREATION_LOCK);
        fs::write(first.path.join("partial"), "keep it")?;
        assert!(reserve_again("other", request.clone()).is_err());
        assert!(reserve_again("agent", Value::Null).is_err());
        assert!(reserve(p, "other", Some(&lease), None, Some("agent"), Value::Null).is_err());
        assert_eq!(fs::read_to_string(first.path.join("partial"))?, "keep it");

        // A retry archives the whole unfinished attempt under a new lease,
        // then reserves the same name and path for the request again.
        let retried = reserve_again("agent", request.clone())?;
        assert_ne!(retried.id, first.id);
        assert_eq!(
            (retried.lease.as_str(), &retried.path, retried.status),
            (lease.as_str(), &first.path, Status::Pending)
        );
        assert!(!retried.path.join("partial").exists());
        let left = archived_attempts(p, &retried)?;
        assert_eq!(left.len(), 1, "{left:?}");
        let kept = left[0]["lease"].as_str().context("leftover lease")?;
        assert_ne!(kept, lease);
        let archive = PathBuf::from(left[0]["archive_path"].as_str().context("archive")?);
        assert_eq!(fs::read_to_string(archive.join("partial"))?, "keep it");
        assert_eq!(fs::read(archive.join(".git/index.lock"))?, marked);
        // Restore refuses the unfinished archive and leaves it as it was.
        let refused = restore(p, "pending", kept).unwrap_err();
        assert_eq!(code(&refused), "unfinished_creation");
        let details = &crate::api::error_json(&refused)["details"];
        assert_eq!(details["archive_path"], json!(archive));
        assert_eq!(fs::read_to_string(archive.join("partial"))?, "keep it");

        // So does a reservation archived explicitly; its data stays there.
        fs::write(retried.path.join("partial"), "keep this too")?;
        let retired = {
            let _lock = workspace_lock(p, &retried.name)?;
            retire(
                p,
                &retried.name,
                &lease,
                Status::Dropped,
                None,
                Keep::Archive,
            )?
        };
        assert_eq!(retired.status, Status::Dropped);
        let refused = restore(p, &retried.name, &lease).unwrap_err();
        assert_eq!(code(&refused), "unfinished_creation");
        let kept = retired.archive.context("missing archive")?;
        assert_eq!(fs::read_to_string(kept.join("partial"))?, "keep this too");
        assert!(!retried.path.exists());
        let public = serde_json::to_value(recoverable(p)?)?;
        assert!(!serde_json::to_string(&public)?.contains(&lease));
        Ok(())
    }

    #[test]
    fn prune_archives_an_expired_unfinished_creation_whole() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let lease = Uuid::new_v4().to_string();
        let again = || reserve(p, "pending", Some(&lease), None, Some("agent"), Value::Null);
        let mut left = again()?;
        fs::write(left.path.join("partial"), "keep it")?;
        let marked = fs::read(left.path.join(".git/index.lock"))?;
        // Until its lease expires, prune leaves it for a retry.
        assert!(prune(p, true)?.is_empty());

        left.heartbeat = 0;
        persist(p, &left)?;
        // Another command still building it holds its lock.
        {
            let _building = workspace_lock(p, "pending")?;
            for apply in [false, true] {
                assert_eq!(prune(p, apply)?[0].reason, Some("busy"));
            }
        }
        assert_eq!(prune(p, false)?[0].reason, Some("archive_eligible"));
        assert_eq!(load(p, "pending")?.lease, lease);
        assert_eq!(fs::read_to_string(left.path.join("partial"))?, "keep it");

        let pruned = prune(p, true)?;
        assert_eq!(
            (pruned[0].reason, pruned[0].available),
            (Some("archived"), false)
        );
        assert!(!exists(&left.path)? && prune(p, true)?.is_empty());

        // The request can still be retried, and names what was archived.
        let retried = again()?;
        assert_eq!((&retried.lease, &retried.path), (&lease, &left.path));
        let attempts = archived_attempts(p, &retried)?;
        assert_eq!(attempts.len(), 1, "{attempts:?}");
        let archive = PathBuf::from(attempts[0]["archive_path"].as_str().context("archive")?);
        assert_eq!(fs::read_to_string(archive.join("partial"))?, "keep it");
        assert_eq!(fs::read(archive.join(".git/index.lock"))?, marked);
        // The archive expires like any other.
        assert_eq!(purge_archived(p, 0, true)?.len(), 1);
        assert!(!exists(&archive)? && exists(&retried.path)?);
        Ok(())
    }

    #[test]
    fn prune_archives_a_creation_stopped_while_placed_and_keeps_foreign_paths() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        // Stopped before the graft was moved to its path, which stayed free
        // for one and was taken by something else for the other.
        let mut placed = Vec::new();
        for name in ["free", "taken", "gone"] {
            let mut r = reserve(p, name, None, None, Some("agent"), Value::Null)?;
            let stage = p.root.join(format!(".pending-{name}"));
            fs::write(r.path.join("partial"), name)?;
            rename_exclusive(&r.path, &stage)?;
            r.transition = Some(Transition::Place {
                from: stage.clone(),
            });
            r.heartbeat = 0;
            persist(p, &r)?;
            placed.push((r, stage));
        }
        fs::create_dir(&placed[1].0.path)?;
        fs::write(placed[1].0.path.join("foreign"), "foreign contents")?;
        fs::remove_dir_all(&placed[2].1)?;

        for (apply, reason) in [(false, "archive_eligible"), (true, "archived")] {
            let reasons: std::collections::HashMap<_, _> = prune(p, apply)?
                .into_iter()
                .map(|entry| (entry.name, entry.reason))
                .collect();
            assert_eq!(reasons["free"], Some(reason));
            assert_eq!(reasons["taken"], Some(reason));
            assert_eq!(reasons["gone"], Some("missing_or_replaced"));
        }
        let records = scan(p)?.records;
        for (r, stage) in &placed[..2] {
            let kept = records.iter().find(|kept| kept.id == r.id).unwrap();
            let archive = kept.archive.as_ref().context("missing archive")?;
            assert_eq!(fs::read_to_string(archive.join("partial"))?, r.name);
            assert!(!exists(stage)?);
        }
        assert_eq!(
            fs::read_to_string(placed[1].0.path.join("foreign"))?,
            "foreign contents"
        );
        // One whose files are gone keeps its record and its lease.
        assert_eq!(load(p, "gone")?.lease, placed[2].0.lease);
        Ok(())
    }

    #[test]
    fn a_rebuilt_graft_still_names_the_archived_attempts_of_its_request() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let lease = Uuid::new_v4().to_string();
        let reserve_again =
            || reserve(p, "pending", Some(&lease), None, Some("agent"), Value::Null);
        drop(reserve_again()?);
        let mut deleted = reserve_again()?;
        let left = archived_attempts(p, &deleted)?;
        assert_eq!(left.len(), 1, "{left:?}");
        let mut records = scan(p)?.records;
        records.retain(|r| r.id != deleted.id);
        // The graft is deleted and rebuilt, twice over.
        let mut rebuilt = deleted.clone();
        for _ in 0..2 {
            let next = Uuid::new_v4().to_string();
            deleted.status = Status::Dropped;
            deleted.rebuilt = Some(next.clone());
            rebuilt.id = Uuid::new_v4().to_string();
            rebuilt.lease = next;
            rebuilt.rebuilt = None;
            records.push(deleted);
            assert_eq!(attempts_of(&records, &rebuilt), left);
            deleted = rebuilt.clone();
        }
        // Another graft of the same name is told nothing about them.
        rebuilt.lease = Uuid::new_v4().to_string();
        assert!(attempts_of(&records, &rebuilt).is_empty());
        Ok(())
    }

    #[test]
    fn occupied_placement_can_be_archived_without_touching_the_occupant() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let lease = Uuid::new_v4().to_string();
        let mut r = reserve(p, "pending", Some(&lease), None, Some("agent"), Value::Null)?;
        let stage = p.root.join(".pending-interrupted");
        fs::write(r.path.join("partial"), "partial work")?;
        rename_exclusive(&r.path, &stage)?;
        r.transition = Some(Transition::Place {
            from: stage.clone(),
        });
        persist(p, &r)?;

        fs::create_dir(&r.path)?;
        fs::write(r.path.join("foreign"), "foreign contents")?;
        assert!(reserve(p, "pending", Some(&lease), None, Some("agent"), Value::Null).is_err());
        assert_eq!(fs::read_to_string(stage.join("partial"))?, "partial work");
        let retired = {
            let _lock = workspace_lock(p, &r.name)?;
            retire(p, &r.name, &r.lease, Status::Dropped, None, Keep::Archive)?
        };
        let archive = retired.archive.context("missing archive")?;
        assert_eq!(fs::read_to_string(archive.join("partial"))?, "partial work");
        assert!(restore(p, &r.name, &r.lease).is_err());
        assert_eq!(
            fs::read_to_string(r.path.join("foreign"))?,
            "foreign contents"
        );
        Ok(())
    }

    #[test]
    fn malformed_journals_cannot_claim_a_source_or_change_the_lifecycle() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let mut pending = reserve(p, "pending", None, None, Some("agent"), Value::Null)?;
        let directory = record_directory(p, false)?;
        let record = directory.join(format!("{}.json", pending.id));
        let before = fs::read(&record)?;
        let foreign = p.root.join("foreign");
        rename_exclusive(&pending.path, &foreign)?;
        fs::write(foreign.join("data"), "preserve")?;
        pending.transition = Some(Transition::Place {
            from: foreign.clone(),
        });
        atomic(&record, &serde_json::to_vec(&pending)?)?;
        assert!(
            reserve(
                p,
                "pending",
                Some(&pending.lease),
                None,
                Some("agent"),
                Value::Null
            )
            .is_err()
        );
        assert_eq!(fs::read_to_string(foreign.join("data"))?, "preserve");
        assert!(!pending.path.exists());

        let original: Value = serde_json::from_slice(&before)?;
        for transition in [
            json!({"action":"move","to": pending.path.join("descendant")}),
            json!({"action":"retire","status":"active"}),
            json!({"action":"restore","lease": pending.lease,"port": pending.port}),
        ] {
            let mut malformed = original.clone();
            malformed["transition"] = transition;
            if malformed["transition"]["action"] == "retire" {
                malformed["archive"] = json!(p.root.join(ARCHIVES).join(&pending.id));
            }
            atomic(&record, &serde_json::to_vec(&malformed)?)?;
            assert!(load(p, &pending.name).is_err());
        }
        assert_eq!(fs::read_to_string(foreign.join("data"))?, "preserve");
        Ok(())
    }

    #[test]
    fn replaying_move_and_prune_keeps_foreign_paths_and_archived_data() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let mut r = f.workspace("agent")?;
        let to = p.root.with_file_name("external checkout");
        let from = r.path.clone();
        r.transition = Some(Transition::Move { to: to.clone() });
        persist(p, &r)?;
        fs::create_dir(&to)?;
        fs::write(to.join("foreign"), "keep at destination")?;
        assert!(move_workspace(p, &r.name, &r.lease, &to).is_err());
        assert_eq!(
            fs::read_to_string(to.join("foreign"))?,
            "keep at destination"
        );
        assert!(from.join(".git/HEAD").is_file());
        rename_exclusive(&to, &to.with_extension("foreign"))?;
        rename_exclusive(&from, &to)?;
        fs::create_dir(&from)?;
        fs::write(from.join("foreign"), "keep at source")?;
        let mut r = move_workspace(p, &r.name, &r.lease, &to)?;
        assert_eq!(r.path, to);
        assert_eq!(fs::read_to_string(from.join("foreign"))?, "keep at source");

        r.heartbeat = 0;
        let (archive, from) = retirement_destination(p, &r)?;
        r.archive = Some(archive.clone());
        r.transition = Some(Transition::Retire {
            from,
            status: Status::Dropped,
        });
        persist(p, &r)?;
        rename_exclusive(&r.path, &archive)?;
        fs::write(archive.join("private"), "recovered")?;
        assert_eq!(prune(p, false)?[0].reason, Some("transition_in_progress"));
        assert_eq!(prune(p, true)?[0].reason, Some("archived"));
        let restored = restore(p, &r.name, &r.lease)?;
        assert_eq!(
            fs::read_to_string(restored.path.join("private"))?,
            "recovered"
        );
        Ok(())
    }

    #[test]
    fn interrupted_move_respects_a_native_linked_checkout_added_after_journaling() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let mut r = f.workspace("agent")?;
        git::bytes(&r.path, &["commit", "-qm", "base", "--allow-empty"])?;
        let base = git::oid(&r.path, "HEAD")?;
        let to = p.root.with_file_name("new location");
        r.transition = Some(Transition::Move { to: to.clone() });
        persist(p, &r)?;
        let linked = p.root.with_file_name("linked checkout");
        git::bytes(
            &r.path,
            &[
                "worktree",
                "add",
                "--detach",
                git::path_str(&linked)?,
                "HEAD",
            ],
        )?;
        let error = move_workspace(p, &r.name, &r.lease, &to).unwrap_err();
        assert!(error.to_string().contains("external Git linked checkouts"));
        assert_eq!(git::oid(&linked, "HEAD")?, base);
        assert_eq!(git::oid(&r.path, "HEAD")?, base);
        assert!(!to.exists());
        Ok(())
    }

    #[test]
    fn retains_inbound_native_checkout_and_dirty_data_on_refused_relocation() -> Result<()> {
        let expect_nested = |operation: &str, error: anyhow::Error| {
            assert!(
                is_nested_git_error(&error),
                "{operation}: expected nested_git_metadata, got {}",
                crate::api::error_json(&error)
            );
        };
        let f = Fixture::new()?;
        let p = &f.project;
        let external = f.workspace("external")?;
        git::bytes(&external.path, &["commit", "-qm", "base", "--allow-empty"])?;
        let mut r = f.workspace("agent")?;
        let nested = r.path.join("nested");
        git::bytes(
            &external.path,
            &[
                "worktree",
                "add",
                "--detach",
                git::path_str(&nested)?,
                "HEAD",
            ],
        )?;
        let dirty = nested.join("private");
        fs::write(&dirty, "preserve this")?;
        let gitfile = fs::read(nested.join(".git"))?;
        let admin = git::absolute_git_dir(&nested)?;
        let backpointer = fs::read(admin.join("gitdir"))?;

        let to = p.root.with_file_name("new workspace location");
        expect_nested(
            "move",
            move_workspace(p, &r.name, &r.lease, &to).unwrap_err(),
        );
        expect_nested("retirement preflight", preflight_retire(p, &r).unwrap_err());
        {
            let _lock = workspace_lock(p, &r.name)?;
            expect_nested(
                "drop",
                retire(p, &r.name, &r.lease, Status::Dropped, None, Keep::Archive).unwrap_err(),
            );
        }
        assert!(load(p, &r.name)?.transition.is_none());
        r.heartbeat = 0;
        persist(p, &r)?;
        assert_eq!(prune(p, false)?[0].reason, Some("nested_git_metadata"));
        assert_eq!(prune(p, true)?[0].reason, Some("nested_git_metadata"));
        assert_eq!(fs::read_to_string(&dirty)?, "preserve this");
        assert_eq!(fs::read(nested.join(".git"))?, gitfile);
        assert_eq!(fs::read(admin.join("gitdir"))?, backpointer);
        git::bytes(&nested, &["status", "--porcelain"])?;

        r.transition = Some(Transition::Move { to: to.clone() });
        persist(p, &r)?;
        expect_nested(
            "move replay at source",
            move_workspace(p, &r.name, &r.lease, &to).unwrap_err(),
        );
        assert!(!to.exists());
        // A manual rename is never adopted while it still contains gitfiles.
        rename_exclusive(&r.path, &to)?;
        expect_nested(
            "repair at destination",
            repair(p, &r.name, &r.lease, &to).unwrap_err(),
        );
        expect_nested(
            "move replay at destination",
            move_workspace(p, &r.name, &r.lease, &to).unwrap_err(),
        );
        assert_eq!(load(p, &r.name)?.path, r.path);
        rename_exclusive(&to, &r.path)?;
        assert_eq!(fs::read_to_string(dirty)?, "preserve this");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn workspace_lock_releases_even_when_its_descriptor_is_still_shared() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let r = f.workspace("agent")?;
        let lock = workspace_lock(p, &r.name)?;
        // A forked process briefly shares this open file description until
        // its exec closes the descriptor. dup reproduces that deterministically.
        let inherited = lock.0.try_clone()?;
        let blocked = workspace_lock(p, &r.name)
            .err()
            .context("lock was bypassed")?;
        assert_eq!(crate::api::error_json(&blocked)["code"], "workspace_busy");
        drop(lock);
        let next = workspace_lock(p, &r.name).context("released lock remained busy")?;
        drop(inherited);
        let blocked = workspace_lock(p, &r.name)
            .err()
            .context("new lock was bypassed")?;
        assert_eq!(crate::api::error_json(&blocked)["code"], "workspace_busy");
        drop(next);
        Ok(())
    }

    #[test]
    fn pending_archive_and_restore_replay_recheck_nested_gitfiles() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let mut r = reserve(p, "pending", None, None, Some("agent"), Value::Null)?;
        let nested = r.path.join("dir");
        fs::create_dir(&nested)?;
        fs::write(nested.join(".git"), "gitdir: missing-external-admin\n")?;
        r.heartbeat = 0;
        {
            let archive = archive_path(p, &r, true)?;
            r.archive = Some(archive.clone());
            r.transition = Some(Transition::Retire {
                status: Status::Dropped,
                from: None,
            });
            persist(p, &r)?;
            assert_eq!(prune(p, true)?[0].reason, Some("nested_git_metadata"));
            assert!(!archive.exists());
            assert!(nested.join(".git").exists());
            // Simulate a previous version that moved the shared directory
            // before completing its journal.
            rename_exclusive(&r.path, &archive)?;
            assert_eq!(prune(p, true)?[0].reason, Some("nested_git_metadata"));
            assert!(archive.join("dir/.git").exists());

            // Simulate the same previous version having committed the archive.
            // It holds an unfinished creation, which restore refuses.
            r.status = Status::Dropped;
            r.transition = None;
            persist(p, &r)?;
            assert_eq!(
                code(&restore(p, &r.name, &r.lease).unwrap_err()),
                "unfinished_creation"
            );
            assert!(archive.join("dir/.git").exists());
            assert!(load_retired(p, &r.name, &r.lease)?.transition.is_none());
            r.transition = Some(Transition::Restore {
                lease: Uuid::new_v4().to_string(),
                port: r.port,
            });
            persist(p, &r)?;
            assert!(is_nested_git_error(
                &restore(p, &r.name, &r.lease).unwrap_err()
            ));
            rename_exclusive(&archive, &r.path)?;
            assert!(is_nested_git_error(
                &restore(p, &r.name, &r.lease).unwrap_err()
            ));
            assert!(r.path.join("dir/.git").exists());
            assert!(load_retired(p, &r.name, &r.lease)?.transition.is_some());
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn relocation_never_follows_payload_symlinks_or_opens_special_files() -> Result<()> {
        use std::{
            ffi::CString,
            os::unix::{ffi::OsStrExt, fs::symlink},
        };
        let f = Fixture::new()?;
        let p = &f.project;
        let r = f.workspace("agent")?;
        let external = p.root.with_file_name("external");
        fs::create_dir(&external)?;
        fs::write(external.join(".git"), "gitdir: never read")?;
        symlink(&external, r.path.join("symlink"))?;
        let fifo = r.path.join("fifo");
        let name = CString::new(fifo.as_os_str().as_bytes())?;
        ensure!(
            unsafe { libc::mkfifo(name.as_ptr(), 0o600) } == 0,
            "create FIFO fixture"
        );
        let to = p.root.with_file_name("new workspace location");
        assert!(move_workspace(p, &r.name, &r.lease, &to).is_err());
        assert!(!to.exists());
        fs::remove_file(fifo)?;
        assert_eq!(move_workspace(p, &r.name, &r.lease, &to)?.path, to);
        assert_eq!(fs::read_link(to.join("symlink"))?, external);
        Ok(())
    }

    #[test]
    fn new_request_ids_require_uuid_v4() -> Result<()> {
        let f = Fixture::new()?;
        for request in [
            "00000000-0000-0000-0000-000000000000",
            "01900000-0000-7000-8000-000000000000",
            "01900000-0000-4000-0000-000000000000",
        ] {
            let error = reserve(
                &f.project,
                "agent",
                Some(request),
                None,
                Some("agent"),
                Value::Null,
            )
            .unwrap_err();
            assert_eq!(crate::api::error_json(&error)["code"], "invalid_request_id");
            assert!(!f.project.root.exists());
        }
        Ok(())
    }

    #[test]
    fn existing_registry_workspace_and_archive_namespaces_are_never_adopted() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        p.root(true)?;
        let foreign = p.root.join("foreign");
        fs::create_dir(&foreign)?;
        fs::write(foreign.join("data"), "preserve")?;
        assert!(reserve(p, "different", None, None, Some("agent"), Value::Null).is_err());
        assert_eq!(fs::read_to_string(foreign.join("data"))?, "preserve");
        assert!(!p.state.join(NAMESPACE).exists());
        rename_exclusive(&foreign, &p.root.with_extension("foreign"))?;

        let legacy = p.state.join("independent");
        fs::create_dir(&legacy)?;
        fs::write(legacy.join("data"), "preserve legacy")?;
        assert!(reserve(p, "different", None, None, Some("agent"), Value::Null).is_err());
        assert_eq!(fs::read_to_string(legacy.join("data"))?, "preserve legacy");
        rename_exclusive(&legacy, &p.state.join("fixture-legacy"))?;

        let r = f.workspace("agent")?;
        let archive = archive_path(p, &r, true)?;
        let archives = archive.parent().context("missing archive directory")?;
        let original = archives.with_file_name("original-archive-root");
        rename_exclusive(archives, &original)?;
        dir(archives)?;
        fs::copy(original.join(CACHE_OWNER), archives.join(CACHE_OWNER))?;
        fs::write(archives.join("foreign"), "preserve archive contents")?;
        assert!(preflight_retire(p, &r).is_err());
        assert!(r.path.join(".git/HEAD").is_file());
        assert_eq!(
            fs::read_to_string(archives.join("foreign"))?,
            "preserve archive contents"
        );
        Ok(())
    }

    #[test]
    fn verifies_reftable_head_through_git() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let mut r = reserve(p, "reftable", None, None, Some("agent"), Value::Null)?;
        let init = git::raw(
            &r.path,
            &[
                "init",
                "-q",
                "--template=",
                "--ref-format=reftable",
                "-b",
                "agent",
            ],
        )?;
        if init.status.code() == Some(129)
            && init.stderr.windows(10).any(|word| word == b"ref-format")
        {
            // Git versions predating the reftable option still support the files backend.
            return Ok(());
        }
        ensure!(
            init.status.success(),
            "Git could not initialize the reftable fixture"
        );
        finish(p, &mut r)?;
        verify(p, &r)?;
        let tables = r.path.join(".git/reftable/tables.list");
        rename_exclusive(&tables, &tables.with_extension("saved"))?;
        assert!(verify(p, &r).is_err());
        Ok(())
    }
}
