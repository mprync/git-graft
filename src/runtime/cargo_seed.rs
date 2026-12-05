//! Seed Cargo's private host/debug build directory with closed sets of registry libraries.
//! Cargo still validates every fingerprint. Unknown layouts and non-relocatable units stay cold.
use crate::{cache, git, recovery, registry, storage};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read,
    path::{Path, PathBuf},
};

pub(crate) fn enabled(primary: &Path) -> bool {
    git::raw(primary, &["config", "--bool", "--get", "graft.cargoSeeds"])
        .is_ok_and(|out| out.status.success() && out.stdout == b"true\n")
}

fn bounded(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let file = cache::open_no_follow(path)?;
    ensure!(
        file.metadata()?.is_file() && file.metadata()?.len() <= limit,
        "unsupported file"
    );
    let mut out = Vec::new();
    file.take(limit + 1).read_to_end(&mut out)?;
    ensure!(out.len() as u64 <= limit, "oversized file");
    Ok(out)
}

fn directory(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_dir() && !registry::is_reparse_point(&meta),
        "unsupported directory"
    );
    Ok(())
}

struct Unit {
    fingerprint: u64,
    dependencies: Vec<u64>,
    files: Vec<PathBuf>,
}

// Rustc's makefile dep-info lists absolute registry paths. Accept only ordinary files from
// one locked package. Spaces in source paths are escaped as backslash-space by rustc.
fn registry_package(
    dep_info: &str,
    registry_src: &Path,
    packages: &BTreeSet<String>,
) -> Option<String> {
    if dep_info.lines().any(|line| line.starts_with("# env-dep:")) {
        return None;
    }
    let (_, inputs) = dep_info.lines().next()?.split_once(": ")?;
    let inputs = inputs.replace("\\ ", "\0");
    let mut package = None;
    for input in inputs.split_ascii_whitespace() {
        let input = PathBuf::from(input.replace('\0', " "));
        let mut parts = input.strip_prefix(registry_src).ok()?.components();
        let registry = parts.next()?;
        let name = parts.next()?.as_os_str().to_str()?;
        let root = registry_src.join(registry).join(name);
        if !packages.contains(name)
            || package.as_deref().is_some_and(|p| p != name)
            || parts.next().is_none()
            || !dunce::canonicalize(&input).ok()?.starts_with(&root)
        {
            return None;
        }
        package = Some(name.to_owned());
    }
    package
}

fn read_unit(
    profile: &Path,
    dir: &str,
    registry_src: &Path,
    packages: &BTreeSet<String>,
) -> Result<Unit> {
    let (package, hash) = dir.rsplit_once('-').context("fingerprint name")?;
    ensure!(
        hash.len() == 16 && hash.bytes().all(|c| c.is_ascii_hexdigit()),
        "unknown layout"
    );
    let folder = Path::new(".fingerprint").join(dir);
    let root = profile.join(&folder);
    directory(&root)?;
    let mut files = Vec::new();
    let mut marker = None;
    for entry in fs::read_dir(&root)? {
        let entry = entry?;
        let name = entry
            .file_name()
            .into_string()
            .ok()
            .context("fingerprint filename")?;
        if name.starts_with("lib-") && !name.contains('.') {
            marker = Some(name.clone());
        }
        files.push(folder.join(name));
    }
    let marker = marker.context("non-library unit")?;
    let krate = &marker[4..];
    ensure!(
        !krate.is_empty()
            && krate
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_'),
        "crate name"
    );
    let allowed = [
        marker.clone(),
        format!("{marker}.json"),
        format!("dep-{marker}"),
        "invoked.timestamp".into(),
    ];
    ensure!(
        files.len() == allowed.len() && allowed.iter().all(|s| files.contains(&folder.join(s))),
        "unknown fingerprint files"
    );
    let raw = bounded(&root.join(&marker), 16)?;
    ensure!(raw.len() == 16, "unfinished fingerprint");
    let encoded = u64::from_str_radix(std::str::from_utf8(&raw)?, 16)?;
    let info: Value =
        serde_json::from_slice(&bounded(&root.join(format!("{marker}.json")), 128 * 1024)?)?;
    ensure!(
        info["rustflags"] == json!([]) && info["compile_kind"] == 0,
        "custom compiler inputs"
    );
    ensure!(
        info["local"]
            .as_array()
            .is_some_and(|inputs| inputs.len() == 1
                && inputs[0]["CheckDepInfo"]["dep_info"].as_str()
                    == Some(&format!("debug/.fingerprint/{dir}/dep-{marker}"))),
        "unknown freshness inputs"
    );
    let dependencies = info["deps"]
        .as_array()
        .context("dependencies")?
        .iter()
        .map(|dep| {
            dep.get(3)
                .and_then(Value::as_u64)
                .context("dependency fingerprint")
        })
        .collect::<Result<Vec<_>>>()?;
    let stem = format!("{krate}-{hash}");
    let dep = Path::new("deps").join(format!("{stem}.d"));
    let raw = bounded(&profile.join(&dep), 4 * 1024 * 1024)?;
    let source = registry_package(std::str::from_utf8(&raw)?, registry_src, packages)
        .context("non-registry input")?;
    ensure!(
        source
            .strip_prefix(package)
            .is_some_and(|s| s.starts_with('-')),
        "package mismatch"
    );
    files.push(dep);
    let rmeta = Path::new("deps").join(format!("lib{stem}.rmeta"));
    ensure!(
        fs::symlink_metadata(profile.join(&rmeta))?.is_file(),
        "missing metadata"
    );
    files.push(rmeta);
    let rlib = Path::new("deps").join(format!("lib{stem}.rlib"));
    if profile.join(&rlib).try_exists()? {
        files.push(rlib);
    }
    Ok(Unit {
        fingerprint: encoded.swap_bytes(),
        dependencies,
        files,
    })
}

fn locked(checkout: &Path) -> Result<(String, BTreeSet<String>)> {
    let bytes = bounded(&checkout.join("Cargo.lock"), 16 * 1024 * 1024)?;
    let lock: toml::Value = toml::from_str(std::str::from_utf8(&bytes)?)?;
    let packages = lock
        .get("package")
        .and_then(toml::Value::as_array)
        .context("no packages")?
        .iter()
        .filter_map(|pkg| {
            let source = pkg.get("source")?.as_str()?;
            let checksum = pkg.get("checksum")?.as_str()?;
            (source.starts_with("registry+") && checksum.len() == 64).then_some(())?;
            Some(format!(
                "{}-{}",
                pkg.get("name")?.as_str()?,
                pkg.get("version")?.as_str()?
            ))
        })
        .collect();
    Ok((blake3::hash(&bytes).to_hex().to_string(), packages))
}

// Rustc writes Make dep-info targets as absolute paths. Keep the registry source
// prerequisites and point the output rules at this copy, including paths with spaces.
fn relocate_dep_info(path: &Path, deps: &Path) -> Result<()> {
    let input = String::from_utf8(bounded(path, 4 * 1024 * 1024)?)?;
    let mut output = String::with_capacity(input.len());
    for line in input.lines() {
        if let Some((old, inputs)) = line.split_once(": ") {
            let name = Path::new(old)
                .file_name()
                .context("invalid dep-info target")?;
            let target = deps.join(name);
            let target = target.to_str().context("non-UTF-8 build directory")?;
            ensure!(
                !target.contains(['\n', '\r']),
                "unsupported build directory"
            );
            output.push_str(&target.replace(' ', "\\ "));
            output.push_str(": ");
            output.push_str(inputs);
        } else {
            output.push_str(line);
        }
        output.push('\n');
    }
    fs::write(path, output)?;
    Ok(())
}

fn digest(path: &Path) -> Result<String> {
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(cache::open_no_follow(path)?)?;
    Ok(hasher.finalize().to_hex().to_string())
}

fn copy_file(source: &Path, target: &Path) -> Result<()> {
    let m = fs::symlink_metadata(source)?;
    ensure!(
        m.is_file() && !registry::is_reparse_point(&m),
        "unsupported Cargo artifact"
    );
    fs::create_dir_all(target.parent().context("artifact parent")?)?;
    storage::clone_file(source, target)?;
    // On Linux FICLONE only clones extents. Preserve Cargo's dependency/output ordering.
    if fs::metadata(target)?.modified()? != m.modified()? {
        fs::File::open(target)?.set_modified(m.modified()?)?;
    }
    Ok(())
}

// A successful producer publishes by a single exclusive rename. Multiple producers never
// wait for one another. Limit a generation's logical size before copying anything.
type Manifest = BTreeMap<PathBuf, (u64, String)>;

fn harvest(
    build: &Path,
    store: &Path,
    registry_src: &Path,
    packages: &BTreeSet<String>,
    existing: &BTreeSet<PathBuf>,
    budget: u64,
) -> Result<Manifest> {
    directory(build)?;
    let profile = build.join("debug");
    directory(&profile)?;
    let fingerprints = profile.join(".fingerprint");
    directory(&fingerprints)?;
    directory(&profile.join("deps"))?;
    // Cargo 1.93 split the build directory lock from the final artifact lock.
    let lock = match cache::open_no_follow(&profile.join(".cargo-build-lock")) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            cache::open_no_follow(&profile.join(".cargo-lock"))?
        }
        result => result?,
    };
    lock.try_lock().context("Cargo build directory is busy")?;
    let mut candidates = Vec::new();
    for entry in fs::read_dir(&fingerprints)? {
        let entry = entry?;
        if let Some(name) = entry.file_name().to_str()
            && let Ok(unit) = read_unit(&profile, name, registry_src, packages)
        {
            candidates.push(unit);
        }
    }
    candidates.sort_by_key(|unit| unit.fingerprint);
    let mut remaining = budget;
    let mut manifest = Manifest::new();
    let mut reusable = BTreeSet::new();
    loop {
        let before = reusable.len();
        for unit in &candidates {
            if reusable.contains(&unit.fingerprint)
                || !unit.dependencies.iter().all(|id| reusable.contains(id))
            {
                continue;
            }
            if unit.files.iter().all(|path| existing.contains(path)) {
                reusable.insert(unit.fingerprint);
                continue;
            }
            if unit.files.iter().any(|path| existing.contains(path)) {
                continue;
            }
            let mut bytes = 0u64;
            for file in &unit.files {
                bytes = bytes
                    .checked_add(fs::symlink_metadata(profile.join(file))?.len())
                    .context("seed size overflow")?;
            }
            if bytes > remaining {
                continue;
            }
            for file in &unit.files {
                let dest = store.join("debug").join(file);
                copy_file(&profile.join(file), &dest)?;
                manifest.insert(file.clone(), (fs::metadata(&dest)?.len(), digest(&dest)?));
            }
            remaining -= bytes;
            reusable.insert(unit.fingerprint);
        }
        if reusable.len() == before {
            break;
        }
    }
    ensure!(
        !reusable.is_empty(),
        "no eligible registry libraries within the remaining seed budget"
    );
    Ok(manifest)
}

fn entry_name_staged(path: &Path) -> bool {
    path.file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.starts_with(".preparing-"))
}

fn stage_bytes(root: &Path) -> Result<u64> {
    directory(root)?;
    let mut bytes = 0u64;
    let mut directories = vec![root.to_owned()];
    while let Some(dir) = directories.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                directories.push(entry.path());
            } else {
                bytes = bytes.saturating_add(fs::symlink_metadata(entry.path())?.len());
            }
        }
    }
    Ok(bytes)
}

pub(crate) struct Seed {
    root: PathBuf,
    generation: String,
    registry_src: PathBuf,
    packages: BTreeSet<String>,
    checkout: PathBuf,
    lock_digest: String,
}

impl Seed {
    pub(crate) fn for_checkout(cache_dir: &Path, checkout: &Path) -> Result<Self> {
        let home = std::env::var_os("CARGO_HOME").map(PathBuf::from).unwrap_or(
            std::env::home_dir()
                .context("no home directory")?
                .join(".cargo"),
        );
        ensure!(home.is_absolute(), "relative Cargo home");
        Self::open(cache_dir, checkout, &home)
    }

    fn open(cache_dir: &Path, checkout: &Path, cargo_home: &Path) -> Result<Self> {
        let (lock, packages) = locked(checkout)?;
        ensure!(!packages.is_empty(), "no registry dependencies");
        let registry_src = cargo_home.join("registry/src");
        let mut key = blake3::Hasher::new();
        key.update(lock.as_bytes());
        key.update(registry_src.as_os_str().as_encoded_bytes());
        let root = cache_dir.join("cargo").join("graft-build-seeds-v1");
        registry::dir(&root)?;
        Ok(Self {
            root,
            generation: key.finalize().to_hex().to_string(),
            registry_src,
            packages,
            checkout: checkout.to_owned(),
            lock_digest: lock,
        })
    }

    fn batches(&self, key: &Path) -> Result<Vec<(PathBuf, Manifest)>> {
        directory(key)?;
        let mut batches = Vec::new();
        for entry in fs::read_dir(key)? {
            let path = entry?.path();
            directory(&path)?;
            let bytes = bounded(&path.join("files.json"), 8 * 1024 * 1024)?;
            ensure!(
                path.file_name().and_then(|n| n.to_str())
                    == Some(blake3::hash(&bytes).to_hex().as_str()),
                "invalid seed manifest"
            );
            batches.push((path, serde_json::from_slice(&bytes)?));
        }
        Ok(batches)
    }

    pub(crate) fn publish(&self, build: &Path) -> Result<usize> {
        directory(build)?;
        let lock = registry::open_lock(&self.root.join("publisher.lock"))?;
        lock.try_lock().context("another build is publishing")?;
        let limit = match std::env::var("GIT_GRAFT_CARGO_SEED_MIB") {
            Ok(value) => value
                .parse::<u64>()
                .context("invalid GIT_GRAFT_CARGO_SEED_MIB")?,
            Err(_) => 2048,
        };
        let mut remaining = limit
            .checked_mul(1024 * 1024)
            .context("invalid Cargo seed budget")?;
        let key = self.root.join(&self.generation);
        let mut existing = BTreeSet::new();
        for entry in fs::read_dir(&self.root)? {
            let path = entry?.path();
            if path.file_name() == Some(std::ffi::OsStr::new("publisher.lock")) {
                continue;
            }
            // A killed publisher may leave an incomplete stage. Charge it against
            // the budget and keep it out of the published index.
            if entry_name_staged(&path) {
                remaining = remaining.saturating_sub(stage_bytes(&path)?);
                continue;
            }
            for (_, manifest) in self.batches(&path)? {
                for (name, (len, _)) in manifest {
                    remaining = remaining.saturating_sub(len);
                    if path == key {
                        existing.insert(name);
                    }
                }
            }
        }
        let stage = cache::private_stage(&self.root, ".preparing-")?;
        let manifest = harvest(
            build,
            stage.path(),
            &self.registry_src,
            &self.packages,
            &existing,
            remaining,
        )?;
        if manifest.is_empty() {
            return Ok(0);
        }
        let bytes = serde_json::to_vec(&manifest)?;
        ensure!(bytes.len() <= 8 * 1024 * 1024, "oversized seed manifest");
        fs::write(stage.path().join("files.json"), &bytes)?;
        ensure!(
            digest(&self.checkout.join("Cargo.lock"))? == self.lock_digest,
            "Cargo.lock changed during the build"
        );
        registry::dir(&key)?;
        recovery::rename_exclusive(
            stage.path(),
            &key.join(blake3::hash(&bytes).to_hex().as_str()),
        )?;
        Ok(manifest.len())
    }

    pub(crate) fn try_donor(&self, cache: &Path, checkout: &Path, build: &Path) -> Result<usize> {
        ensure!(
            build.join("debug/.fingerprint").is_dir(),
            "no completed build"
        );
        let donor = Self::for_checkout(cache, checkout)?;
        ensure!(
            self.generation == donor.generation,
            "different Cargo inputs"
        );
        donor.publish(build)
    }

    pub(crate) fn populated(&self) -> bool {
        self.root
            .join(&self.generation)
            .read_dir()
            .is_ok_and(|mut entries| entries.next().is_some())
    }

    pub(crate) fn attach(&self, build: &Path) -> Result<usize> {
        let existing = registry::exists(build)?;
        if existing {
            directory(build)?;
            ensure!(
                !registry::exists(&build.join("debug"))?,
                "private debug directory already exists"
            );
        }
        let key = self.root.join(&self.generation);
        ensure!(key.try_exists()?, "no matching seed");
        let batches = self.batches(&key)?;
        ensure!(!batches.is_empty(), "no completed seed");
        let stage = cache::private_stage(
            build.parent().context("build directory parent")?,
            ".cargo-seed-",
        )?;
        let mut count = 0;
        for (src, manifest) in batches {
            let profile = src.join("debug");
            directory(&profile)?;
            count += manifest.len();
            for (rel, (len, hash)) in &manifest {
                use std::path::Component;
                ensure!(
                    rel.components().all(|c| matches!(c, Component::Normal(_))),
                    "invalid artifact path"
                );
                let parent = rel.parent().context("artifact parent")?;
                ensure!(
                    matches!(parent.to_str(), Some("deps"))
                        || (parent.parent() == Some(Path::new(".fingerprint"))
                            && parent.file_name().is_some()),
                    "unexpected artifact path"
                );
                for part in parent.ancestors().filter(|p| !p.as_os_str().is_empty()) {
                    directory(&profile.join(part))?;
                }
                let file = profile.join(rel);
                ensure!(fs::symlink_metadata(&file)?.len() == *len, "changed seed");
                let target = stage.path().join("debug").join(rel);
                copy_file(&file, &target)?;
                ensure!(digest(&target)? == *hash, "seed content changed");
                if rel.extension().is_some_and(|ext| ext == "d") {
                    relocate_dep_info(&target, &build.join("debug/deps"))?;
                }
            }
        }
        ensure!(
            digest(&self.checkout.join("Cargo.lock"))? == self.lock_digest,
            "Cargo.lock changed during seed attachment"
        );
        if existing {
            recovery::rename_exclusive(&stage.path().join("debug"), &build.join("debug"))?;
        } else {
            recovery::rename_exclusive(stage.path(), build)?;
        }
        Ok(count)
    }
}

pub(crate) fn setup(project: &registry::Project) -> Result<Value> {
    ensure!(
        project.repo.join("Cargo.toml").is_file(),
        "no Cargo.toml in the primary checkout"
    );
    cache::prepare_package_roots(project)?;
    let seed = Seed::for_checkout(&project.state.join("cache"), &project.repo)?;
    // Only this explicitly requested setup probes Cargo. An ordinary add runs no Cargo code.
    let output = std::process::Command::new("cargo")
        .current_dir(&project.repo)
        .args([
            "metadata",
            "--format-version=1",
            "--no-deps",
            "--offline",
            "--locked",
        ])
        .output()?;
    ensure!(
        output.status.success(),
        "Cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let metadata: Value = serde_json::from_slice(&output.stdout)?;
    let build = metadata["build_directory"]
        .as_str()
        .or_else(|| metadata["target_directory"].as_str())
        .context("Cargo did not report a build directory")?;
    git::bytes(
        &project.repo,
        &["config", "--local", "graft.cargoSeeds", "true"],
    )?;
    Ok(
        json!({"enabled":true,"build_directory":build,"publication":receipt(seed.publish(Path::new(build)))}),
    )
}

pub(crate) fn receipt(result: Result<usize>) -> Value {
    match result {
        Ok(count) => json!({"count":count}),
        Err(error) => json!({"skipped":error.to_string()}),
    }
}

/// The directory reserved during add can be used only while it is the same
/// private, ignored directory.
pub(crate) fn private_target(checkout: &Path, storage: &Value) -> Option<PathBuf> {
    let target = checkout.join("target");
    let recorded: cache::DirectoryIdentity =
        serde_json::from_value(storage["cargo_seed"]["target_identity"].clone()).ok()?;
    let current = cache::directory_identity(&target).ok()?;
    (recorded.names(&current) && crate::layer::install_path_ignored(checkout, "target").ok()?)
        .then_some(target)
}

/// Only attach into a vacant, ignored directory inside the new graft. A configured
/// external build directory belongs to its owner and is never populated from here.
pub(crate) fn direct(
    project: &registry::Project,
    checkout: &Path,
    try_active_donors: impl FnOnce(&Seed),
) -> Value {
    let target = checkout.join("target");
    let operation = (|| {
        ensure!(!registry::exists(&target)?, "target is occupied");
        ensure!(
            crate::layer::install_path_ignored(checkout, "target")?,
            "target is not ignored"
        );
        // Reserve a new private target so terminal and managed commands can use the
        // same artifacts. Its recorded identity prevents reusing a replacement.
        fs::create_dir(&target)?;
        let identity = cache::directory_identity(&target)?;
        let attached = (|| {
            let root = project.state.join("cache");
            let consumer = Seed::for_checkout(&root, checkout)?;
            if !consumer.populated() {
                if consumer
                    .try_donor(&root, &project.repo, &project.repo.join("target"))
                    .is_err()
                {
                    try_active_donors(&consumer);
                }
                ensure!(
                    consumer.populated(),
                    "no completed matching dependency build"
                );
            }
            consumer.attach(&target)
        })();
        let mut value = receipt(attached);
        value["target_identity"] = serde_json::to_value(identity)?;
        Ok(value)
    })();
    operation.unwrap_or_else(|e: anyhow::Error| json!({"skipped":e.to_string()}))
}
