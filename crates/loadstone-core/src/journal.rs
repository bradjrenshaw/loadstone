//! The install journal (SPEC 10): a failed install leaves every folder it
//! touched as it found it.
//!
//! Before an install overwrites or deletes anything (a game file, a copy of
//! the mod placed without Loadstone, the previous version's files, a kept
//! original, the install record), the journal keeps what was there: a file
//! about to be deleted is moved into the journal (copied when it can't be
//! moved, such as across drives), and one about to be overwritten is copied.
//! Files and folders the install creates are noted as it creates them.
//! Every note is appended to the journal's log before the change it covers,
//! so a log that outlives its process (Loadstone was closed mid-install) can
//! still be replayed.
//!
//! On failure [`Journal::roll_back`] undoes the notes newest first. On
//! success [`Journal::commit`] deletes the log, which is the commit point,
//! then the kept copies; a log that can't be deleted just then (a scanner
//! holds it open) gets a marker beside it instead, so it is never replayed
//! over the finished install. A journal whose roll back could not finish (the
//! game holds a file open) stays on disk holding only what is left, and
//! [`Journal::recover`] finishes it before the next install or uninstall of
//! that package.
//!
//! [`Journal::untracked`] performs the same operations without recording
//! anything, for uninstall, actions, and launch lists.

use std::collections::HashSet;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context as _, Result};
use serde::{Deserialize, Serialize};

use crate::track::make_writable;

const LOG: &str = "log.jsonl";
/// Beside a log that could not be deleted: the journal has nothing left to
/// do, and the log must not be replayed.
const DONE: &str = "done";

/// The journal could not keep a copy of something about to be removed, so
/// it was left where it is. Unlike a file that merely could not be deleted,
/// this fails the install: going on would break the promise to put
/// everything back.
#[derive(Debug)]
pub struct KeepFailed(String);

impl std::fmt::Display for KeepFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "failed to keep a copy of {} before removing it", self.0)
    }
}

impl std::error::Error for KeepFailed {}

/// One change the install made, with what undoes it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum Entry {
    /// `path` held a file, or with `tree` a folder, now kept at `saved`
    /// inside the journal.
    #[serde(rename_all = "camelCase")]
    Saved { path: PathBuf, saved: String, tree: bool },
    /// Nothing was at `path`; whatever is there now goes.
    Absent { path: PathBuf },
    /// The install created this folder; it goes once empty.
    DirCreated { path: PathBuf },
    /// The install removed this empty folder; it comes back.
    DirRemoved { path: PathBuf },
}

struct Active {
    dir: PathBuf,
    log: Option<std::fs::File>,
    entries: Vec<Entry>,
    /// Paths whose state before the install is already kept.
    captured: HashSet<PathBuf>,
    /// Folders kept whole: everything under them is captured too.
    trees: Vec<PathBuf>,
    next: usize,
}

/// See the module documentation.
pub struct Journal {
    active: Option<Active>,
}

impl Journal {
    /// Perform operations directly, recording nothing.
    pub fn untracked() -> Self {
        Journal { active: None }
    }

    /// Start recording into `dir`, which must not hold an unfinished
    /// journal ([`Journal::recover`] first).
    pub fn begin(dir: &Path) -> Result<Self> {
        if dir.exists() {
            remove_tree_force(dir)
                .with_context(|| format!("failed to clear the old install journal at {}", dir.display()))?;
        }
        std::fs::create_dir_all(dir).with_context(|| format!("failed to create {}", dir.display()))?;
        let log = std::fs::OpenOptions::new()
            .create_new(true)
            .append(true)
            .open(dir.join(LOG))
            .with_context(|| format!("failed to create {}", dir.join(LOG).display()))?;
        Ok(Journal {
            active: Some(Active {
                dir: dir.to_path_buf(),
                log: Some(log),
                entries: Vec::new(),
                captured: HashSet::new(),
                trees: Vec::new(),
                next: 0,
            }),
        })
    }

    /// Whether `dir` holds a journal that was never committed or whose
    /// roll back did not finish.
    pub fn is_pending(dir: &Path) -> bool {
        dir.join(LOG).is_file() && !dir.join(DONE).exists()
    }

    /// Finish a journal left in `dir`: roll it back if its log is there,
    /// and remove what is left. Returns whether anything was rolled back.
    pub fn recover(dir: &Path, stop: &Path) -> Result<bool> {
        if !dir.exists() {
            return Ok(false);
        }
        let log = dir.join(LOG);
        if !Self::is_pending(dir) {
            // Finished, but not all of it could be removed then.
            discard(dir)?;
            prune_up(dir, stop);
            return Ok(false);
        }
        let text = std::fs::read_to_string(&log).with_context(|| format!("failed to read {}", log.display()))?;
        // A line cut short by a crash is the last one, written before its
        // change was made; skipping it loses nothing.
        let entries: Vec<Entry> = text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
        let journal = Journal {
            active: Some(Active {
                dir: dir.to_path_buf(),
                log: None,
                entries,
                captured: HashSet::new(),
                trees: Vec::new(),
                next: 0,
            }),
        };
        journal.roll_back(stop)?;
        Ok(true)
    }

    fn captured(&self, path: &Path) -> bool {
        match &self.active {
            None => true,
            Some(a) => a.captured.contains(path) || a.trees.iter().any(|t| path.starts_with(t)),
        }
    }

    fn record(&mut self, entry: Entry) -> Result<()> {
        let Some(a) = &mut self.active else { return Ok(()) };
        if let Some(log) = &mut a.log {
            let mut line = serde_json::to_string(&entry)?;
            line.push('\n');
            log.write_all(line.as_bytes())
                .and_then(|()| log.flush())
                .with_context(|| format!("failed to write the install journal at {}", a.dir.display()))?;
        }
        match &entry {
            Entry::Saved { path, tree: true, .. } => a.trees.push(path.clone()),
            Entry::Saved { path, .. } | Entry::Absent { path } => {
                a.captured.insert(path.clone());
            }
            Entry::DirCreated { .. } | Entry::DirRemoved { .. } => {}
        }
        a.entries.push(entry);
        Ok(())
    }

    /// Forget the last entry: the change it announced did not happen.
    fn unrecord(&mut self) {
        if let Some(a) = &mut self.active {
            if let Some(Entry::Saved { path, tree, .. }) = a.entries.pop() {
                if tree {
                    a.trees.retain(|t| t != &path);
                } else {
                    a.captured.remove(&path);
                }
            }
        }
    }

    fn next_name(&mut self) -> (String, PathBuf) {
        let a = self.active.as_mut().expect("only an active journal saves copies");
        let name = a.next.to_string();
        a.next += 1;
        let at = a.dir.join(&name);
        (name, at)
    }

    /// Create `dir` and its missing parents, noting each one created.
    pub fn create_dirs(&mut self, dir: &Path) -> Result<()> {
        if dir.is_dir() {
            return Ok(());
        }
        if self.active.is_some() {
            let mut missing = Vec::new();
            let mut at = Some(dir);
            while let Some(d) = at {
                if d.as_os_str().is_empty() || d.exists() {
                    break;
                }
                missing.push(d.to_path_buf());
                at = d.parent();
            }
            // Outermost first, so the roll back removes innermost first.
            for d in missing.into_iter().rev() {
                self.record(Entry::DirCreated { path: d })?;
            }
        }
        std::fs::create_dir_all(dir).with_context(|| format!("failed to create {}", dir.display()))
    }

    /// Call before writing `path`: creates its folder, and keeps a copy of
    /// the file there now (or notes that there is none).
    pub fn before_write(&mut self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            self.create_dirs(parent)?;
        }
        if self.captured(path) {
            return Ok(());
        }
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.is_file() => {
                let (name, at) = self.next_name();
                std::fs::copy(path, &at).with_context(|| {
                    format!("failed to keep a copy of {} before replacing it", path.display())
                })?;
                self.record(Entry::Saved { path: path.to_path_buf(), saved: name, tree: false })
            }
            // A folder or link in the way: the write itself fails or goes
            // through the link, as it would without a journal.
            Ok(_) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.record(Entry::Absent { path: path.to_path_buf() })
            }
            Err(e) => Err(e).with_context(|| format!("failed to read {}", path.display())),
        }
    }

    /// Delete a file (read-only ones too); a missing file is fine. Kept by
    /// moving it into the journal, or by a copy when it can't be moved.
    pub fn remove_file(&mut self, path: &Path) -> Result<()> {
        let meta = match std::fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e).with_context(|| format!("failed to read {}", path.display())),
        };
        if !self.captured(path) && (meta.is_file() || meta.file_type().is_symlink()) {
            let (name, at) = self.next_name();
            // Noted before the move: a crash between the two leaves a note
            // with no copy, which the roll back skips.
            self.record(Entry::Saved { path: path.to_path_buf(), saved: name, tree: false })?;
            if std::fs::rename(path, &at).is_ok() {
                return Ok(());
            }
            // It can't be moved (another drive, or the game holds it open):
            // copied under a temporary name and renamed once whole, so a
            // kept copy that exists is never one cut short by a crash.
            let part = part_name(&at);
            let copied =
                meta.is_file() && std::fs::copy(path, &part).and_then(|_| std::fs::rename(&part, &at)).is_ok();
            if !copied {
                self.unrecord();
                make_writable(&part).ok();
                let _ = std::fs::remove_file(&part);
                return Err(KeepFailed(path.display().to_string()).into());
            }
        }
        let removed = make_writable(path).and_then(|()| match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        });
        removed.with_context(|| format!("failed to remove {}", path.display()))
    }

    /// Delete a folder and everything in it, kept whole.
    pub fn remove_tree(&mut self, path: &Path) -> Result<()> {
        if !path.exists() {
            return Ok(());
        }
        if !self.captured(path) {
            let (name, at) = self.next_name();
            self.record(Entry::Saved { path: path.to_path_buf(), saved: name, tree: true })?;
            if std::fs::rename(path, &at).is_ok() {
                return Ok(());
            }
            // As for a file: whole under a temporary name first.
            let part = part_name(&at);
            if let Err(e) = copy_tree(path, &part).and_then(|()| Ok(std::fs::rename(&part, &at)?)) {
                self.unrecord();
                let _ = remove_tree_force(&part);
                return Err(e).with_context(|| format!("failed to keep a copy of {} before removing it", path.display()));
            }
        }
        std::fs::remove_dir_all(path).with_context(|| format!("failed to remove {}", path.display()))
    }

    /// Remove tracked files, then prune the folders they leave empty, up to
    /// the roots. Returns one message per file that could not be removed;
    /// fails when a copy of one could not be kept first ([`KeepFailed`]).
    pub fn remove_files(&mut self, files: &[PathBuf], stop_roots: &[PathBuf]) -> Result<Vec<String>> {
        let mut errors = Vec::new();
        let mut parents = Vec::new();
        for file in files {
            if let Err(e) = self.remove_file(file) {
                if e.is::<KeepFailed>() {
                    return Err(e);
                }
                errors.push(format!("{e:#}"));
            }
            if let Some(p) = file.parent() {
                parents.push(p.to_path_buf());
            }
        }
        self.prune_empty_dirs(parents, stop_roots);
        Ok(errors)
    }

    /// Remove each empty folder, then its parents as they empty in turn,
    /// stopping at the roots. Nothing here is an error.
    pub fn prune_empty_dirs(&mut self, mut dirs: Vec<PathBuf>, stop_roots: &[PathBuf]) {
        dirs.sort();
        dirs.dedup();
        // Deepest first so nested empties collapse upward.
        dirs.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
        for mut dir in dirs {
            loop {
                if stop_roots.iter().any(|r| &dir == r) {
                    break;
                }
                if std::fs::remove_dir(&dir).is_err() {
                    break; // not empty, missing, or in use: all fine
                }
                // A note that can't be written loses only an empty folder.
                let _ = self.record(Entry::DirRemoved { path: dir.clone() });
                match dir.parent() {
                    Some(p) => dir = p.to_path_buf(),
                    None => break,
                }
            }
        }
    }

    /// The install succeeded: drop the journal. Removing the log is the
    /// commit, or marking it done when it can't be removed just now; the
    /// copies are removed after it. Fails only when neither could be done,
    /// and then the install must not be reported as finished: the log would
    /// be replayed over it later. The journal is still whole then, to roll
    /// back with.
    pub fn commit(&mut self, stop: &Path) -> Result<()> {
        let Some(a) = &mut self.active else { return Ok(()) };
        drop(a.log.take());
        discard(&a.dir)?;
        prune_up(&a.dir, stop);
        self.active = None;
        Ok(())
    }

    /// The install failed: undo every change, newest first. What can't be
    /// undone now stays in the journal for [`Journal::recover`], and the
    /// error says which paths.
    pub fn roll_back(self, stop: &Path) -> Result<()> {
        let Some(mut a) = self.active else { return Ok(()) };
        drop(a.log.take());
        let mut left: Vec<Entry> = Vec::new();
        let mut reasons: Vec<String> = Vec::new();
        for entry in a.entries.iter().rev() {
            if let Err(e) = undo(&a.dir, entry) {
                reasons.push(format!("{e:#}"));
                left.push(entry.clone());
            } else if let Entry::DirCreated { path } = entry {
                // Kept while something failed: once the file in it can go,
                // so can the folder.
                if path.is_dir() {
                    left.push(entry.clone());
                }
            }
        }
        if reasons.is_empty() {
            // Everything is back. A log that can't be removed or marked
            // done would only be replayed over the same state.
            let _ = discard(&a.dir);
            prune_up(&a.dir, stop);
            return Ok(());
        }
        left.reverse();
        let mut text = String::new();
        for entry in &left {
            text.push_str(&serde_json::to_string(entry)?);
            text.push('\n');
        }
        let log = a.dir.join(LOG);
        let tmp = a.dir.join("log.tmp");
        if std::fs::write(&tmp, text).and_then(|()| std::fs::rename(&tmp, &log)).is_err() {
            reasons.push(format!("failed to update {}", log.display()));
        }
        bail!("{}\n{}", crate::t!("engine-rollback-incomplete"), reasons.join("\n"))
    }
}

/// Undo one entry.
fn undo(dir: &Path, entry: &Entry) -> Result<()> {
    match entry {
        Entry::DirRemoved { path } => {
            std::fs::create_dir_all(path).with_context(|| format!("failed to recreate {}", path.display()))
        }
        Entry::DirCreated { path } => match std::fs::remove_dir(path) {
            Ok(()) => Ok(()),
            // Not empty: something else lives there now, and stays.
            Err(_) if !path.is_dir() || !is_empty_dir(path) => Ok(()),
            Err(e) => Err(e).with_context(|| format!("failed to remove {}", path.display())),
        },
        Entry::Absent { path } => match std::fs::symlink_metadata(path) {
            Err(_) => Ok(()),
            Ok(meta) if meta.is_dir() => {
                let _ = std::fs::remove_dir(path);
                Ok(())
            }
            Ok(_) => {
                make_writable(path).ok();
                std::fs::remove_file(path).with_context(|| format!("failed to remove {}", path.display()))
            }
        },
        Entry::Saved { path, saved, tree: false } => {
            let kept = dir.join(saved);
            if std::fs::symlink_metadata(&kept).is_err() {
                return Ok(()); // it was never moved
            }
            if same_content(&kept, path) {
                // The same bytes, but the install may have cleared the
                // read-only flag (or changed the mode) to write them.
                same_permissions(&kept, path);
                make_writable(&kept).ok();
                let _ = std::fs::remove_file(&kept);
                return Ok(());
            }
            put_back_file(&kept, path)
        }
        Entry::Saved { path, saved, tree: true } => {
            let kept = dir.join(saved);
            if !kept.exists() {
                return Ok(());
            }
            // Anything at the folder now was written after it was kept.
            if path.exists() {
                let _ = remove_tree_force(path);
            }
            if !path.exists() {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)
                        .with_context(|| format!("failed to create {}", parent.display()))?;
                }
                if std::fs::rename(&kept, path).is_ok() {
                    return Ok(());
                }
            }
            // Something there can't be removed now, or the kept folder
            // can't be moved back. Its files are copied back and the kept
            // folder stays whole until all of it is done, so a try that
            // stops partway can start over without losing a file.
            copy_back_tree(&kept, path)?;
            remove_extras(&kept, path)?;
            let _ = remove_tree_force(&kept);
            Ok(())
        }
    }
}

/// Put the kept file back at `path`, replacing whatever is there: a move
/// when it can be, else a copy (the kept file stays until the copy is
/// whole, so a copy cut short can be retried).
fn put_back_file(kept: &Path, path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("failed to create {}", parent.display()))?;
    }
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.is_dir() {
            bail!("failed to put back {}: a folder is in the way", path.display());
        }
        make_writable(path).ok();
        if meta.file_type().is_symlink() {
            let _ = std::fs::remove_file(path);
        }
    }
    if std::fs::rename(kept, path).is_ok() {
        return Ok(());
    }
    std::fs::copy(kept, path).with_context(|| format!("failed to put back {}", path.display()))?;
    make_writable(kept).ok();
    let _ = std::fs::remove_file(kept);
    Ok(())
}

/// Copy every file of the kept folder `from` back into `to`, leaving
/// `from` as it is.
fn copy_back_tree(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to).with_context(|| format!("failed to create {}", to.display()))?;
    for entry in std::fs::read_dir(from).with_context(|| format!("failed to read {}", from.display()))? {
        let entry = entry?;
        let src = entry.path();
        let dest = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_back_tree(&src, &dest)?;
        } else if same_content(&src, &dest) {
            same_permissions(&src, &dest);
        } else {
            if let Ok(meta) = std::fs::symlink_metadata(&dest) {
                if meta.is_dir() {
                    bail!("failed to put back {}: a folder is in the way", dest.display());
                }
                make_writable(&dest).ok();
            }
            std::fs::copy(&src, &dest).with_context(|| format!("failed to put back {}", dest.display()))?;
        }
    }
    Ok(())
}

/// Remove what is under `at` that the kept folder `kept` does not have:
/// files and folders written after it was kept.
fn remove_extras(kept: &Path, at: &Path) -> Result<()> {
    for entry in std::fs::read_dir(at).with_context(|| format!("failed to read {}", at.display()))? {
        let entry = entry?;
        let path = entry.path();
        let twin = kept.join(entry.file_name());
        let is_dir = entry.file_type()?.is_dir();
        match std::fs::symlink_metadata(&twin) {
            Ok(meta) if is_dir && meta.is_dir() => remove_extras(&twin, &path)?,
            Ok(meta) if !is_dir && !meta.is_dir() => {}
            _ => remove_tree_force(&path).with_context(|| format!("failed to remove {}", path.display()))?,
        }
    }
    Ok(())
}

/// Give `path` the permissions of `kept` (the read-only flag, the mode).
fn same_permissions(kept: &Path, path: &Path) {
    if let (Ok(want), Ok(have)) = (std::fs::metadata(kept), std::fs::metadata(path)) {
        if want.permissions() != have.permissions() {
            let _ = std::fs::set_permissions(path, want.permissions());
        }
    }
}

/// Where a copy is written before it takes its kept name.
fn part_name(at: &Path) -> PathBuf {
    let mut name = at.as_os_str().to_os_string();
    name.push(".part");
    PathBuf::from(name)
}

/// Drop a journal that has nothing left to do. The log goes first; when it
/// can't be deleted (a scanner holds it open), a marker beside it says it
/// is done, and the rest is removed by the next [`Journal::recover`].
fn discard(dir: &Path) -> Result<()> {
    let log = dir.join(LOG);
    match std::fs::remove_file(&log) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return std::fs::write(dir.join(DONE), b"")
                .with_context(|| format!("failed to remove {} ({e})", log.display()));
        }
    }
    let _ = remove_tree_force(dir);
    Ok(())
}

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to).with_context(|| format!("failed to create {}", to.display()))?;
    for entry in std::fs::read_dir(from).with_context(|| format!("failed to read {}", from.display()))? {
        let entry = entry?;
        let src = entry.path();
        let dest = to.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree(&src, &dest)?;
        } else if kind.is_file() {
            std::fs::copy(&src, &dest).with_context(|| format!("failed to copy {}", src.display()))?;
        } else {
            bail!("{} is a link; it can't be kept", src.display());
        }
    }
    Ok(())
}

/// Remove a folder, clearing read-only flags first (Windows refuses to
/// delete read-only files).
fn remove_tree_force(dir: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(dir)?;
    if !meta.is_dir() {
        make_writable(dir).ok();
        return std::fs::remove_file(dir);
    }
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        let _ = remove_tree_force(&path);
    }
    std::fs::remove_dir(dir)
}

/// Remove the journal's empty parent folders, stopping at `stop`.
fn prune_up(dir: &Path, stop: &Path) {
    let mut at = dir.parent();
    while let Some(d) = at {
        if d == stop || !d.starts_with(stop) || std::fs::remove_dir(d).is_err() {
            break;
        }
        at = d.parent();
    }
}

fn is_empty_dir(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_none())
}

/// Whether two paths hold regular files with the same bytes.
fn same_content(a: &Path, b: &Path) -> bool {
    let (Ok(ma), Ok(mb)) = (std::fs::symlink_metadata(a), std::fs::symlink_metadata(b)) else {
        return false;
    };
    if !ma.is_file() || !mb.is_file() || ma.len() != mb.len() {
        return false;
    }
    let (Ok(mut fa), Ok(mut fb)) = (std::fs::File::open(a), std::fs::File::open(b)) else {
        return false;
    };
    let mut ba = vec![0u8; 64 * 1024];
    let mut bb = vec![0u8; 64 * 1024];
    loop {
        let Ok(n) = fa.read(&mut ba) else { return false };
        if n == 0 {
            return true;
        }
        if fb.read_exact(&mut bb[..n]).is_err() || ba[..n] != bb[..n] {
            return false;
        }
    }
}
