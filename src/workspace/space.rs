//! What in a graft exists nowhere else, and discarding the ignored files
//! that do not. Merge, remove and prune all decide with [`unique_work`].
use std::{
    fs, io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use uuid::Uuid;

use super::registry::{
    IGNORED, Record, archives_dir, has_linked_checkouts, in_primary_branches, is_nested_git_error,
    sync_directory, unmerged_refs_at,
};
use crate::{
    git, include,
    recovery::rename_exclusive,
    registry::{Project, check_relocation_tree, is_reparse_point, owned_directory},
};

/// One kind of work found only in a graft.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Found {
    /// The prune reason it maps to: `nested_git_metadata`,
    /// `linked_checkouts`, `dirty` or `changed`.
    pub reason: &'static str,
    /// What it is, for the person: "a stash", "untracked files".
    pub what: String,
}

impl Found {
    fn new(reason: &'static str, what: impl Into<String>) -> Self {
        Self {
            reason,
            what: what.into(),
        }
    }
}

/// The work in graft `r`, its files at `path`, that exists nowhere else:
/// nested Git repositories, external linked checkouts, changes to tracked
/// files, untracked files that are not ignored, `--include` copies the graft
/// changed, and refs no branch of the `primary` checkout contains. A ref at
/// `merged`, the tip a merge just took (a squash merge leaves it in no
/// branch), is not unique either. Every other ignored file is disposable,
/// and so are the files Graft put there at `add` while unchanged. Fails
/// while a Git operation is in progress, and with `hidden_changes` while a
/// present file is marked assume-unchanged or skip-worktree, since Git's
/// status hides edits to it; a sparse graft's skipped files are absent.
pub(super) fn unique_work(
    r: &Record,
    path: &Path,
    primary: &Path,
    merged: Option<&str>,
) -> Result<Vec<Found>> {
    git::check_idle(path)?;
    let mut found = Vec::new();
    if let Err(error) = check_relocation_tree(path) {
        if !is_nested_git_error(&error) {
            return Err(error);
        }
        found.push(Found::new("nested_git_metadata", "a nested Git repository"));
    }
    if has_linked_checkouts(path)? {
        found.push(Found::new("linked_checkouts", "linked checkouts"));
    }
    let (ignored, changes): (Vec<_>, Vec<_>) =
        super::without_graft_files(path, &r.storage, git::changes(path)?)
            .into_iter()
            .partition(|change| change.status == "!!");
    if changes.iter().any(|change| change.status != "??") {
        found.push(Found::new("dirty", "changes to tracked files"));
    }
    if changes.iter().any(|change| change.status == "??") {
        found.push(Found::new("dirty", "untracked files"));
    }
    let (copies, _) = include::split_changed_copies(path, &r.storage, ignored);
    found.extend(
        copies
            .iter()
            .map(|copy| Found::new("dirty", format!("changed included file {}", copy.path))),
    );
    found.extend(
        unmerged_refs_at(r, path)?
            .into_iter()
            .filter(|(_, oid)| {
                !oid.as_deref()
                    .is_some_and(|oid| merged == Some(oid) || in_primary_branches(primary, oid))
            })
            .map(|(what, _)| Found::new("changed", what)),
    );
    Ok(found)
}

/// The ignored entries of graft `r`, its files at `path`, that exist
/// elsewhere or nowhere worth keeping: every ignored file or directory Git
/// lists, except the `--include` copies the graft changed. Fails while a Git
/// operation is in progress, and when the graft holds a nested Git
/// repository, which an ignored directory could hold.
pub(super) fn disposable_ignored(r: &Record, path: &Path) -> Result<Vec<git::Change>> {
    git::check_idle(path)?;
    check_relocation_tree(path)?;
    let ignored: Vec<_> = git::changes(path)?
        .into_iter()
        .filter(|change| change.status == "!!")
        .collect();
    let left = super::without_graft_files(path, &r.storage, ignored.clone());
    let (copies, _) = include::split_changed_copies(path, &r.storage, left);
    Ok(ignored
        .into_iter()
        .filter(|change| !copies.iter().any(|copy| copy.name == change.name))
        .collect())
}

/// Move the disposable ignored files of graft `r` out of it, into a fresh
/// directory `.ignored-ID` in the archives directory for the next cleanup
/// to delete, and return how many entries were moved. Each entry is moved
/// as it is: a link is moved, never followed. An entry below a link or
/// reparse point is refused, and nothing further is moved.
pub(super) fn discard_ignored(p: &Project, r: &Record) -> Result<usize> {
    let entries = disposable_ignored(r, &r.path)?;
    discard(p, r, entries)
}

fn discard(p: &Project, r: &Record, entries: Vec<git::Change>) -> Result<usize> {
    let sources = entries
        .iter()
        .map(|change| entry_path(&r.path, &change.name))
        .collect::<Result<Vec<_>>>()?;
    if sources.is_empty() {
        return Ok(0);
    }
    let archives = archives_dir(p, true)?;
    let destination = archives.join(format!("{IGNORED}{}", Uuid::new_v4()));
    fs::create_dir(&destination)?;
    sync_directory(&archives)?;
    let mut moved = 0;
    for source in &sources {
        // Checked again just before the move: a directory replaced by a
        // link since Git listed it must not move what the link points to.
        within_real_directories(&r.path, source)?;
        match rename_exclusive(source, &destination.join(moved.to_string())) {
            Ok(()) => moved += 1,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("set aside {}", source.display()));
            }
        }
    }
    sync_directory(&destination)?;
    Ok(moved)
}

/// The path in graft `root` of the entry Git named `name`, once every
/// directory above it is checked to be a real directory.
fn entry_path(root: &Path, name: &[u8]) -> Result<PathBuf> {
    let relative = include::relative(name.strip_suffix(b"/").unwrap_or(name))
        .context("Git named an ignored path outside the graft")?;
    let path = root.join(relative);
    within_real_directories(root, &path)?;
    Ok(path)
}

/// Refuse `path` unless the graft `root` and every directory between them
/// is an ordinary directory, not a link or reparse point.
fn within_real_directories(root: &Path, path: &Path) -> Result<()> {
    owned_directory(root)?;
    let mut parent = path.parent();
    while let Some(directory) = parent
        && directory != root
    {
        let metadata = fs::symlink_metadata(directory)?;
        ensure!(
            metadata.is_dir() && !is_reparse_point(&metadata),
            "{} is not an ordinary directory, so the ignored files below it are kept",
            directory.display()
        );
        parent = directory.parent();
    }
    ensure!(
        parent == Some(root),
        "{} is outside the graft",
        path.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::json;

    use super::*;
    use crate::{include, workspace::registry::tests::Fixture};

    fn reasons(found: &[Found]) -> Vec<&'static str> {
        found.iter().map(|found| found.reason).collect()
    }

    fn whats(found: &[Found]) -> Vec<&str> {
        found.iter().map(|found| found.what.as_str()).collect()
    }

    fn exclude(graft: &Path, pattern: &str) -> Result<()> {
        let info = graft.join(".git").join("info");
        fs::create_dir_all(&info)?;
        let file = info.join("exclude");
        let mut lines = fs::read_to_string(&file).unwrap_or_default();
        lines.push_str(pattern);
        lines.push('\n');
        fs::write(file, lines)?;
        Ok(())
    }

    fn commit(graft: &Path, file: &str, body: &str) -> Result<String> {
        fs::write(graft.join(file), body)?;
        git::bytes(graft, &["add", file])?;
        git::bytes(graft, &["commit", "-qm", file])?;
        git::oid(graft, "HEAD")
    }

    #[test]
    fn only_work_found_nowhere_else_is_unique() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;

        let clean_with_build = f.expired_at_base("build")?;
        exclude(&clean_with_build.path, "build/")?;
        fs::create_dir_all(clean_with_build.path.join("build"))?;
        fs::write(clean_with_build.path.join("build").join("out"), "binary\n")?;
        assert!(unique_work(&clean_with_build, &clean_with_build.path, &p.repo, None)?.is_empty());
        assert_eq!(
            disposable_ignored(&clean_with_build, &clean_with_build.path)?
                .iter()
                .map(|change| change.path.as_str())
                .collect::<Vec<_>>(),
            ["build/"]
        );

        let untracked = f.expired_at_base("untracked")?;
        fs::write(untracked.path.join("notes"), "mine\n")?;
        let found = unique_work(&untracked, &untracked.path, &p.repo, None)?;
        assert_eq!(reasons(&found), ["dirty"]);
        assert_eq!(whats(&found), ["untracked files"]);

        let edited = f.expired_at_base("edited")?;
        fs::write(edited.path.join("tracked"), "edited\n")?;
        let found = unique_work(&edited, &edited.path, &p.repo, None)?;
        assert_eq!(reasons(&found), ["dirty"]);
        assert_eq!(whats(&found), ["changes to tracked files"]);

        let stash = f.expired_at_base("stash")?;
        fs::write(stash.path.join("tracked"), "stashed\n")?;
        git::bytes(&stash.path, &["stash", "-q"])?;
        let found = unique_work(&stash, &stash.path, &p.repo, None)?;
        assert_eq!(reasons(&found), ["changed"]);
        assert_eq!(whats(&found), ["a stash"]);

        let merged = f.expired_at_base("merged")?;
        let tip = commit(&merged.path, "feature", "done\n")?;
        assert_eq!(
            whats(&unique_work(&merged, &merged.path, &p.repo, None)?),
            ["commits on branch agent"]
        );
        git::bytes(
            &p.repo,
            &["fetch", "-q", git::path_str(&merged.path)?, "agent"],
        )?;
        git::bytes(&p.repo, &["merge", "-q", "--ff-only", &tip])?;
        assert!(unique_work(&merged, &merged.path, &p.repo, None)?.is_empty());
        Ok(())
    }

    #[test]
    fn a_git_operation_in_progress_is_refused() -> Result<()> {
        let f = Fixture::new()?;
        let r = f.expired_at_base("busy")?;
        fs::write(r.path.join(".git").join("MERGE_HEAD"), "0\n")?;
        assert!(unique_work(&r, &r.path, &f.project.repo, None).is_err());
        assert!(discard_ignored(&f.project, &r).is_err());
        Ok(())
    }

    #[test]
    fn files_git_status_hides_are_refused_not_judged() -> Result<()> {
        use crate::workspace::registry::tests::code;
        let f = Fixture::new()?;
        let p = &f.project;
        for flag in ["--skip-worktree", "--assume-unchanged"] {
            for edited in [false, true] {
                let r = f.expired_at_base(&format!("hidden-{}-{edited}", &flag[2..6]))?;
                git::bytes(&r.path, &["update-index", flag, "tracked"])?;
                let before = fs::read(r.path.join("tracked"))?;
                if edited {
                    fs::write(r.path.join("tracked"), "hidden edit\n")?;
                    // Git's status shows nothing for the edit.
                    assert!(git::changes(&r.path)?.is_empty());
                }
                let refused = unique_work(&r, &r.path, &p.repo, None).unwrap_err();
                assert_eq!(code(&refused), "hidden_changes", "{flag} {edited}");
                let refused = discard_ignored(p, &r).unwrap_err();
                assert_eq!(code(&refused), "hidden_changes", "{flag} {edited}");
                let expected = if edited {
                    b"hidden edit\n".to_vec()
                } else {
                    before
                };
                assert_eq!(fs::read(r.path.join("tracked"))?, expected);
            }
        }

        // A skip-worktree file left out of the checkout, as a sparse graft
        // has them, hides nothing.
        let sparse = f.expired_at_base("sparse")?;
        git::bytes(
            &sparse.path,
            &["update-index", "--skip-worktree", "tracked"],
        )?;
        fs::remove_file(sparse.path.join("tracked"))?;
        assert!(unique_work(&sparse, &sparse.path, &p.repo, None)?.is_empty());
        Ok(())
    }

    #[test]
    fn the_merged_tip_counts_as_merged() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let r = f.expired_at_base("squash")?;
        // The commit reaches the primary only as a squash: no branch of the
        // primary contains it.
        commit(&r.path, "feature", "done\n")?;
        let tip = git::oid(&r.path, "HEAD")?;
        assert_eq!(
            reasons(&unique_work(&r, &r.path, &p.repo, None)?),
            ["changed"]
        );
        assert!(unique_work(&r, &r.path, &p.repo, Some(&tip))?.is_empty());

        // Another commit after the merged tip is still the graft's own, and
        // so is a stash, whatever was merged.
        commit(&r.path, "later", "more\n")?;
        assert_eq!(
            reasons(&unique_work(&r, &r.path, &p.repo, Some(&tip))?),
            ["changed"]
        );
        Ok(())
    }

    #[test]
    fn changed_include_copies_are_unique_and_kept_by_discards() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let mut r = f.expired_at_base("include")?;
        fs::write(p.repo.join(".env"), "SECRET=1\n")?;
        let receipt = include::copy(
            &p.repo,
            &r.path,
            &include::Patterns::Requested(vec![".env".to_owned()]),
            false,
            &[],
        )?;
        assert_eq!(receipt["files"], 1, "{receipt}");
        r.storage = json!({"included": receipt});
        exclude(&r.path, "build/")?;
        fs::create_dir_all(r.path.join("build"))?;
        fs::write(r.path.join("build").join("out"), "binary\n")?;

        // An unchanged copy comes from the primary.
        assert!(unique_work(&r, &r.path, &p.repo, None)?.is_empty());

        // Sleep past the change time's resolution so the edit shows.
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(r.path.join(".env"), "SECRET=2\n")?;
        let found = unique_work(&r, &r.path, &p.repo, None)?;
        assert_eq!(reasons(&found), ["dirty"]);
        assert_eq!(whats(&found), ["changed included file .env"]);
        assert_eq!(discard_ignored(p, &r)?, 1);
        assert!(r.path.join(".env").exists() && !r.path.join("build").exists());
        assert_eq!(fs::read_to_string(r.path.join(".env"))?, "SECRET=2\n");
        Ok(())
    }

    #[test]
    fn copies_whose_list_is_unreadable_are_kept() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;
        let mut r = f.expired_at_base("lost")?;
        r.storage = json!({"included": {"files": 1}});
        exclude(&r.path, ".env")?;
        fs::write(r.path.join(".env"), "SECRET=1\n")?;
        assert_eq!(
            whats(&unique_work(&r, &r.path, &p.repo, None)?),
            ["changed included file .env"]
        );
        assert!(disposable_ignored(&r, &r.path)?.is_empty());
        assert_eq!(discard_ignored(p, &r)?, 0);
        assert!(r.path.join(".env").exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn discarding_ignored_files_moves_links_not_their_targets() -> Result<()> {
        use std::os::unix::fs::symlink;
        let f = Fixture::new()?;
        let p = &f.project;
        let r = f.expired_at_base("links")?;
        let outside = f.project.repo.parent().unwrap().join("outside");
        fs::create_dir(&outside)?;
        fs::write(outside.join("keep"), "theirs\n")?;
        fs::write(outside.join("x"), "theirs\n")?;
        symlink(&outside, r.path.join("build"))?;
        symlink(&outside, r.path.join("deep"))?;
        exclude(&r.path, "build")?;
        exclude(&r.path, "deep")?;

        assert_eq!(discard_ignored(p, &r)?, 2);
        assert!(outside.join("keep").exists() && outside.join("x").exists());
        assert!(r.path.join("build").symlink_metadata().is_err());
        assert!(r.path.join("deep").symlink_metadata().is_err());

        // An entry below a link, as when a directory is replaced by a link
        // after Git listed it, is refused and nothing is moved.
        symlink(&outside, r.path.join("deep"))?;
        let entries = vec![
            change("other"),
            git::Change {
                status: "!!".to_owned(),
                path: "deep/x".to_owned(),
                name: b"deep/x".to_vec(),
            },
        ];
        fs::write(r.path.join("other"), "ignored\n")?;
        assert!(discard(p, &r, entries).is_err());
        assert!(outside.join("x").exists() && r.path.join("other").exists());
        Ok(())
    }

    #[cfg(unix)]
    fn change(name: &str) -> git::Change {
        git::Change {
            status: "!!".to_owned(),
            path: name.to_owned(),
            name: name.as_bytes().to_vec(),
        }
    }

    #[test]
    fn a_nested_repository_or_linked_checkout_is_unique() -> Result<()> {
        let f = Fixture::new()?;
        let p = &f.project;

        let nested = f.expired_at_base("nested")?;
        exclude(&nested.path, "sub/")?;
        let sub = nested.path.join("sub");
        fs::create_dir(&sub)?;
        git::bytes(&sub, &["init", "-q", "--template="])?;
        assert_eq!(
            reasons(&unique_work(&nested, &nested.path, &p.repo, None)?),
            ["nested_git_metadata"]
        );
        // Its ignored files hold the nested repository: none are discarded.
        assert!(discard_ignored(p, &nested).is_err());
        assert!(sub.join(".git").exists());

        let linked = f.expired_at_base("linked")?;
        fs::create_dir_all(linked.path.join(".git").join("worktrees").join("elsewhere"))?;
        assert_eq!(
            reasons(&unique_work(&linked, &linked.path, &p.repo, None)?),
            ["linked_checkouts"]
        );
        Ok(())
    }
}
