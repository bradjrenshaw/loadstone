//! Registry resolution (SPEC §2): turning registry sources into local
//! directories of package files, and resolving a package id through the
//! scope chain — full package files first, then link files, innermost
//! registry first. Links nest: a linked registry's own links are followed
//! too, each narrowing what may be resolved through it.
//!
//! Remote registries are fetched as repo zipballs (no API token, no rate
//! limit) and only their `loadstone-packages/*.json` entries are kept, in a
//! per-source cache directory. A fetch failure falls back to the cached
//! copy when one exists.

use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context as _, Result};

use crate::source;
use crate::types::{GameManifest, Kind, LinkEntry, ProjectManifest};

/// One directory of package files plus where it came from.
#[derive(Debug, Clone)]
pub struct Scope {
    pub dir: PathBuf,
    /// `github:owner/repo` when the directory is a fetched checkout of that
    /// repo; None for plain local directories.
    pub source: Option<String>,
    /// The linked registries this one was reached through, innermost
    /// first, not counting the configured ones (SPEC 2.1). Empty for a
    /// configured registry and for the target of a link held by one.
    pub via: Vec<Scope>,
}

#[derive(Debug, Clone)]
pub struct ResolvedPackage {
    pub manifest: ProjectManifest,
    /// The scope the package file was found in — the innermost scope for
    /// this package's own references (its game, its dependencies).
    pub scope: Scope,
    /// The repo its releases come from: the manifest's `source` field, or
    /// the scope's source when absent (SPEC §2 default).
    pub release_source: Option<String>,
    /// Reached through a tester-only link (SPEC 2.3).
    pub testers: bool,
    /// Tester access to this package, in the registry that lists it
    /// (SPEC 2.3).
    pub access: TesterAccess,
}

pub use crate::testers::TesterAccess;

/// Fetches a registry source into a local directory of package files.
/// Injectable so tests can map sources to fixture directories.
pub trait RegistryFetcher {
    fn fetch(&mut self, source: &str) -> Result<PathBuf>;

    /// Fetch just the named packages (and the files they reference) when
    /// the source supports something cheaper than a full checkout.
    /// Defaults to a full fetch.
    fn fetch_packages(&mut self, source: &str, wanted: &[String]) -> Result<PathBuf> {
        let _ = wanted;
        self.fetch(source)
    }
}

/// Package ids double as file names in raw-fetch URLs; only plain slugs
/// may travel there, so a link file cannot steer the request elsewhere.
fn is_plain_id(id: &str) -> bool {
    !id.is_empty()
        && !id.contains("..")
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
}

/// Repo-relative path of a package file named by id (the documented
/// convention), fetched from the default branch on the allowlist fast path.
fn package_path(id: &str) -> String {
    format!("loadstone-packages/{id}.json")
}

/// The real fetcher: local paths pass through; `github:` sources download a
/// zipball of the default branch and extract `loadstone-packages/*.json`.
pub struct HttpFetcher {
    cache_root: PathBuf,
    log: Box<dyn FnMut(&str)>,
}

impl HttpFetcher {
    pub fn new(cache_root: Option<PathBuf>, log: Box<dyn FnMut(&str)>) -> Result<Self> {
        let cache_root = match cache_root {
            Some(r) => r,
            None => dirs::data_local_dir()
                .context("no local data directory")?
                .join("Loadstone")
                .join("registries"),
        };
        prune_snapshots(&cache_root.join(SNAPSHOTS));
        Ok(Self { cache_root, log })
    }

    /// Store what was just downloaded and say where to read it from: a
    /// snapshot folder that holds exactly these files and is never rewritten,
    /// so nothing another thread or another Loadstone fetches can change what
    /// this lookup reads. The shared `cache` folder is refreshed too, but only
    /// as the copy to fall back on when a later fetch fails.
    fn keep(&self, cache: &Path, files: &[(String, Vec<u8>)]) -> Result<PathBuf> {
        let _ = replace_cache(cache, files);
        let key = cache.file_name().unwrap_or_default().to_string_lossy().into_owned();
        snapshot(&self.cache_root.join(SNAPSHOTS), &key, files)
    }
}

/// Folder under the cache root holding the snapshots (see `HttpFetcher::keep`).
const SNAPSHOTS: &str = ".snapshots";
/// A snapshot nobody has asked for in this long is deleted.
const SNAPSHOT_KEPT: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 60 * 60);

/// A name unique to this call, for a folder written beside its final place.
fn scratch_name(base: &Path, tag: &str) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut name = base.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{tag}-{}-{n}", std::process::id()));
    base.with_file_name(name)
}

/// The folder `<root>/<key>@<hash of the files>`, holding exactly `files`.
/// Its name is its content, so whoever gets this path reads these bytes
/// whatever is fetched afterwards. Beside it, `<name>.used` records when it
/// was last asked for (see `prune_snapshots`).
fn snapshot(root: &Path, key: &str, files: &[(String, Vec<u8>)]) -> Result<PathBuf> {
    let mut sorted: Vec<&(String, Vec<u8>)> = files.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut all = Vec::new();
    for (name, data) in sorted {
        all.extend_from_slice(&(name.len() as u64).to_le_bytes());
        all.extend_from_slice(name.as_bytes());
        all.extend_from_slice(&(data.len() as u64).to_le_bytes());
        all.extend_from_slice(data);
    }
    let hash = crate::release::sha256_bytes(&all);
    let dir = root.join(format!("{key}@{}", &hash[..hash.len().min(24)]));
    std::fs::create_dir_all(root).with_context(|| format!("failed to create {}", root.display()))?;
    // Marked as in use before it is looked at, so a prune running now spares it.
    let _ = std::fs::write(used_marker(&dir), b"");
    if cache_holds(&dir, files) {
        return Ok(dir);
    }
    let fresh = scratch_name(&dir, "new");
    std::fs::create_dir_all(&fresh)?;
    for (name, data) in files {
        std::fs::write(fresh.join(name), data)
            .with_context(|| format!("failed to write {}", fresh.display()))?;
    }
    // Whole before it gets its name. Losing the rename to someone storing the
    // same files is fine; a folder under that name holding anything else is
    // damaged, and this lookup reads its own copy instead.
    if std::fs::rename(&fresh, &dir).is_ok() {
        return Ok(dir);
    }
    if cache_holds(&dir, files) {
        let _ = std::fs::remove_dir_all(&fresh);
        return Ok(dir);
    }
    let _ = std::fs::write(used_marker(&fresh), b"");
    Ok(fresh)
}

fn used_marker(snapshot: &Path) -> PathBuf {
    let mut name = snapshot.file_name().unwrap_or_default().to_os_string();
    name.push(".used");
    snapshot.with_file_name(name)
}

/// Delete snapshots last asked for more than `SNAPSHOT_KEPT` ago. A long
/// running manager may still be reading one it fetched days back, hence the
/// generous age.
fn prune_snapshots(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let old = |path: &Path| {
        std::fs::metadata(path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|at| at.elapsed().ok())
            .is_some_and(|age| age > SNAPSHOT_KEPT)
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let marker = used_marker(&path);
        if if marker.exists() { old(&marker) } else { old(&path) } {
            let _ = std::fs::remove_dir_all(&path);
            let _ = std::fs::remove_file(&marker);
        }
    }
}

impl RegistryFetcher for HttpFetcher {
    fn fetch(&mut self, source: &str) -> Result<PathBuf> {
        // Local directory registries: use as-is.
        if !source::is_remote(source) {
            let dir = PathBuf::from(source);
            if dir.is_dir() {
                return Ok(dir);
            }
            bail!(
                "{}",
                crate::t!("core-registry-not-found", source = source, formats = source::formats())
            );
        }

        let (provider, repo) = source::parse(source)?;
        let cache = self.cache_root.join(provider.cache_key(&repo));

        match fetch_packages_zipball(source) {
            Ok(files) => {
                if files.is_empty() {
                    bail!("{}", crate::t!("core-registry-no-packages", source = source));
                }
                self.keep(&cache, &files)
            }
            Err(e) => {
                if cache.is_dir() {
                    (self.log)(&crate::t!(
                        "core-registry-using-cache",
                        source = source,
                        error = e.to_string()
                    ));
                    Ok(cache)
                } else {
                    Err(e).with_context(|| crate::t!("core-registry-fetch-failed", source = source))
                }
            }
        }
    }

    /// Allowlisted links skip the repo zipball: each named package file
    /// sits at a static raw URL (`loadstone-packages/<id>.json` — file
    /// named by id, the documented convention), so a few KB of JSON no
    /// longer costs a whole-repo download. The mod's game package and any
    /// dependency files hosted alongside come too; ones that 404 are
    /// expected (hosted in an outer scope instead). Any required file
    /// missing or unparsable falls back to the zipball path, so repos
    /// that ignore the naming convention still resolve. So does a link
    /// file under an allowlisted id: the source is a registry of links,
    /// whose game packages and further links the chain needs whole. A link
    /// file that is only referenced (a dependency the repo links to) is
    /// kept like any other file and followed from the cached copy.
    fn fetch_packages(&mut self, source: &str, wanted: &[String]) -> Result<PathBuf> {
        if !source::is_remote(source)
            || wanted.is_empty()
            || !wanted.iter().all(|id| is_plain_id(id))
        {
            return self.fetch(source);
        }
        let (provider, repo) = source::parse(source)?;

        let mut files: Vec<(String, Vec<u8>)> = Vec::new();
        let mut seen: std::collections::BTreeSet<String> = Default::default();
        // (id, required): the allowlisted ids must resolve; referenced
        // game/dependency files are best-effort.
        let mut queue: Vec<(String, bool)> =
            wanted.iter().map(|id| (id.clone(), true)).collect();
        let mut complete = true;
        while let Some((id, required)) = queue.pop() {
            if !seen.insert(id.clone()) {
                continue;
            }
            let bytes = match source::default_branch_file(source, &package_path(&id)) {
                Ok(b) => b,
                Err(_) => {
                    if required {
                        complete = false;
                        break;
                    }
                    continue;
                }
            };
            let text = String::from_utf8_lossy(&bytes);
            let Ok(doc) =
                serde_json::from_str::<serde_json::Value>(text.trim_start_matches('\u{feff}'))
            else {
                if required {
                    complete = false;
                    break;
                }
                continue;
            };
            // A link file under an allowlisted id: the source is a registry
            // of links, which is fetched whole so its own game packages
            // come along.
            if required && doc.get("kind").and_then(serde_json::Value::as_str) == Some("link") {
                complete = false;
                break;
            }
            if let Some(game) = doc.get("game").and_then(serde_json::Value::as_str) {
                if is_plain_id(game) {
                    queue.push((game.to_string(), false));
                }
            }
            if let Some(deps) = doc.get("dependencies").and_then(serde_json::Value::as_array) {
                for dep in deps {
                    if let Some(dep_id) = dep.get("id").and_then(serde_json::Value::as_str) {
                        if is_plain_id(dep_id) {
                            queue.push((dep_id.to_string(), false));
                        }
                    }
                }
            }
            files.push((format!("{id}.json"), bytes));
        }
        if !complete || files.is_empty() {
            return self.fetch(source);
        }

        let cache = self.cache_root.join(provider.cache_key(&repo));
        self.keep(&cache, &files)
    }
}

/// Make the shared cache folder hold exactly `files`: the copy read when a
/// later fetch fails (offline). The page, the release list and the update
/// check each resolve on their own thread, and a second Loadstone may be
/// running, so it is never left half written: a cache that already holds
/// these files is left alone, and otherwise the new copy is written beside it
/// and renamed into place.
fn replace_cache(cache: &Path, files: &[(String, Vec<u8>)]) -> Result<()> {
    if cache_holds(cache, files) {
        return Ok(());
    }
    let (fresh, old) = (scratch_name(cache, "new"), scratch_name(cache, "old"));
    std::fs::create_dir_all(&fresh)?;
    for (name, data) in files {
        std::fs::write(fresh.join(name), data)?;
    }
    // A folder cannot be renamed over one that has files in it, so the old
    // copy steps aside first. Another writer may win either rename; then its
    // copy stands, fetched at the same moment as this one.
    let had_old = std::fs::rename(cache, &old).is_ok();
    let placed = std::fs::rename(&fresh, cache);
    if had_old {
        let _ = std::fs::remove_dir_all(&old);
    }
    if placed.is_err() {
        let _ = std::fs::remove_dir_all(&fresh);
        if !cache.is_dir() {
            placed.with_context(|| format!("failed to write {}", cache.display()))?;
        }
    }
    Ok(())
}

/// Whether `cache` holds exactly `files`: the same names, the same bytes.
fn cache_holds(cache: &Path, files: &[(String, Vec<u8>)]) -> bool {
    let Ok(entries) = std::fs::read_dir(cache) else {
        return false;
    };
    if entries.count() != files.len() {
        return false;
    }
    files
        .iter()
        .all(|(name, data)| std::fs::read(cache.join(name)).is_ok_and(|have| have == *data))
}

/// Download a repo archive and pull out `<top>/loadstone-packages/*.json`.
/// Tries the default branch, then main, then master.
fn fetch_packages_zipball(src: &str) -> Result<Vec<(String, Vec<u8>)>> {
    let mut last_err = None;
    for rev in [
        source::ArchiveRef::DefaultBranch,
        source::ArchiveRef::Branch("main"),
        source::ArchiveRef::Branch("master"),
    ] {
        // GitHub sometimes answers a bad ref with an HTML page and HTTP 200
        // instead of a 404, so a non-zip payload also advances the fallback.
        match source::archive(src, None, rev, |_| {}).and_then(|bytes| extract_packages(&bytes)) {
            Ok(files) => return Ok(files),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap())
}

fn extract_packages(zip_bytes: &[u8]) -> Result<Vec<(String, Vec<u8>)>> {
    let mut archive =
        zip::ZipArchive::new(Cursor::new(zip_bytes)).context("registry zipball is not a zip")?;
    let mut out = Vec::new();
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        let name = entry.name().replace('\\', "/");
        if name.ends_with('/') {
            continue;
        }
        // <repo-ref>/loadstone-packages/<file>.json — exactly one dir deep.
        let mut parts = name.split('/');
        let (_top, dir, file) = (parts.next(), parts.next(), parts.next());
        if dir != Some("loadstone-packages") || parts.next().is_some() {
            continue;
        }
        let Some(file) = file else { continue };
        if !file.ends_with(".json") || file.contains("..") {
            continue;
        }
        let mut data = Vec::new();
        entry.read_to_end(&mut data)?;
        out.push((file.to_string(), data));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Resolution through the scope chain.

/// How many links deep a chain may go: configured registry, link, linked
/// registry, link, and so on. Deeper links are not followed, so a long or
/// looping chain costs a bounded number of fetches.
pub const MAX_LINK_DEPTH: usize = 8;

pub struct Resolver<'a> {
    pub scopes: Vec<Scope>,
    pub fetcher: &'a mut dyn RegistryFetcher,
    /// The tester passwords the user entered (SPEC 2.3). Each is tried
    /// against the testers file of the registry that lists a package, so a
    /// password unlocks only what its own registry, or its own package,
    /// says it does.
    pub passwords: Vec<String>,
    /// The mods the last [`Resolver::list_mods`] could not list because
    /// their package files are written for a newer Loadstone (SPEC 17). A
    /// frontend shows them as unavailable until Loadstone is updated.
    pub too_new: Vec<TooNew>,
    /// Sources fetched so far, the configured registries included, so a
    /// source reached by several links is fetched once per resolver.
    pub(crate) fetched: std::collections::BTreeMap<String, Fetched>,
}

/// A linked source this resolver already fetched.
#[derive(Debug, Clone)]
pub(crate) enum Fetched {
    /// The whole `loadstone-packages/` directory.
    Full(PathBuf),
    /// Only these packages and the files they reference.
    Partial(Vec<String>, PathBuf),
    /// It could not be fetched; not tried again by this resolver, so a
    /// dead link costs its wait once however many links lead to it.
    Failed,
}

/// A mod whose package file is written for a newer Loadstone. Only what
/// can be trusted across versions is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TooNew {
    pub id: String,
    /// The package's `name` when it is still a plain string, else its id.
    pub name: String,
}

impl TooNew {
    fn of(doc: &serde_json::Value) -> Self {
        let id = doc_id(doc).to_string();
        let name = match doc.get("name").and_then(serde_json::Value::as_str) {
            Some(name) if !name.trim().is_empty() => name.to_string(),
            _ => id.clone(),
        };
        TooNew { id, name }
    }
}

type Docs = Vec<(PathBuf, serde_json::Value)>;

fn read_docs(dir: &Path) -> Result<Docs> {
    let mut out = Vec::new();
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .with_context(|| format!("failed to read {}", dir.display()))?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
        .collect();
    files.sort();
    for file in files {
        let text = std::fs::read_to_string(&file)?;
        if let Ok(doc) = serde_json::from_str::<serde_json::Value>(text.trim_start_matches('\u{feff}'))
        {
            out.push((file, doc));
        }
    }
    Ok(out)
}

fn doc_kind(doc: &serde_json::Value) -> &str {
    doc.get("kind").and_then(serde_json::Value::as_str).unwrap_or("mod")
}

fn doc_id(doc: &serde_json::Value) -> &str {
    doc.get("id").and_then(serde_json::Value::as_str).unwrap_or("")
}

/// A project package file (mod, tool or library) with this id.
fn is_project(doc: &serde_json::Value, id: &str) -> bool {
    doc_id(doc) == id && !matches!(doc_kind(doc), "link" | "game" | "testers")
}

fn has_links(docs: &Docs) -> bool {
    docs.iter().any(|(_, doc)| doc_kind(doc) == "link")
}

/// One registry reached while walking the chain: a configured one, or the
/// target of a link followed from another.
struct Frame {
    /// Its directory, source, and the registries it was reached through.
    scope: Scope,
    /// The ids that may be resolved here: every link on the way narrows it
    /// to its own allowlist. None when every link on the way was open.
    allow: Option<Vec<String>>,
    /// Reached through a tester-only link somewhere on the way (SPEC 2.3).
    testers: bool,
    /// The testers file covering the packages found here (SPEC 2.3): a
    /// registry's own, where a registry is one the user configured or one
    /// that holds links; otherwise that of the registry holding the link
    /// that led here, or failing that the nearest one further out.
    lister: Option<crate::testers::TestersFile>,
    /// One of the configured registries, not a link target.
    configured: bool,
    /// Links followed to get here.
    depth: usize,
    /// The sources on the way here, so a link back to one is not followed.
    ancestors: Vec<String>,
}

impl Frame {
    /// Whether `id` may be resolved through the links that led here.
    fn allows(&self, id: &str) -> bool {
        self.allow.as_ref().is_none_or(|allow| allow.iter().any(|p| p == id))
    }

    /// The registry this frame is, as a scope for what it links to: first
    /// in their chain, followed by the registries it was reached through.
    /// A configured registry is already in every chain, so it adds none.
    fn chain_for_children(&self) -> Vec<Scope> {
        if self.configured {
            return Vec::new();
        }
        self.scope.chain()
    }
}

/// What a walk follows.
#[derive(Clone, Copy)]
struct Walk<'a> {
    /// Only links that can provide this id; None for all of them.
    id: Option<&'a str>,
    /// Follow tester-only links even with no tester password saved.
    every_tester_link: bool,
    /// A configured registry that can't be read is skipped, not an error.
    lenient: bool,
}

/// The ids allowed through a link, given those allowed on the way to it:
/// an open link passes on what came before; an allowlist narrows it.
fn narrow(before: &Option<Vec<String>>, link: &[String]) -> Option<Vec<String>> {
    match (before, link.is_empty()) {
        (None, true) => None,
        (None, false) => Some(link.to_vec()),
        (Some(before), true) => Some(before.clone()),
        (Some(before), false) => Some(before.iter().filter(|id| link.contains(id)).cloned().collect()),
    }
}

impl Scope {
    /// This scope followed by the registries it was reached through,
    /// innermost first: the start of the chain its references resolve in.
    pub fn chain(&self) -> Vec<Scope> {
        let mut out = vec![Scope { dir: self.dir.clone(), source: self.source.clone(), via: Vec::new() }];
        out.extend(self.via.iter().cloned());
        out
    }
}

impl<'a> Resolver<'a> {
    /// Build scopes from registry sources (profile order = innermost first).
    pub fn from_sources(
        sources: &[String],
        fetcher: &'a mut dyn RegistryFetcher,
    ) -> Result<Self> {
        let mut scopes = Vec::new();
        let mut resolver = Resolver::new(Vec::new(), fetcher);
        for source in sources {
            let dir = resolver.fetcher.fetch(source)?;
            let src = source::is_remote(source).then(|| source.clone());
            // A link that leads back to a configured registry reuses this
            // copy; fetching part of it again would replace its cache.
            if let Some(src) = &src {
                resolver.fetched.insert(src.clone(), Fetched::Full(dir.clone()));
            }
            scopes.push(Scope { dir, source: src, via: Vec::new() });
        }
        resolver.scopes = scopes;
        Ok(resolver)
    }

    /// A resolver over scopes already on disk.
    pub fn new(scopes: Vec<Scope>, fetcher: &'a mut dyn RegistryFetcher) -> Self {
        Resolver { scopes, fetcher, passwords: Vec::new(), too_new: Vec::new(), fetched: Default::default() }
    }

    /// Fetch a linked source: whole when `wanted` is None, else just those
    /// packages if the fetcher can. Reuses an earlier fetch that covers
    /// it; a second, different selection from one source fetches it whole,
    /// since both share one cache directory.
    fn fetch_link(&mut self, source: &str, wanted: Option<&[String]>) -> Result<PathBuf> {
        let full = match (self.fetched.get(source), wanted) {
            (Some(Fetched::Failed), _) => bail!("{source} could not be fetched"),
            (Some(Fetched::Full(dir)), _) => return Ok(dir.clone()),
            (Some(Fetched::Partial(had, dir)), Some(wanted)) if wanted.iter().all(|id| had.contains(id)) => {
                return Ok(dir.clone())
            }
            (Some(Fetched::Partial(..)), _) | (None, None) => true,
            (None, Some(_)) => false,
        };
        let fetched = match wanted {
            Some(wanted) if !full => self
                .fetcher
                .fetch_packages(source, wanted)
                .map(|dir| (Fetched::Partial(wanted.to_vec(), dir.clone()), dir)),
            _ => self.fetcher.fetch(source).map(|dir| (Fetched::Full(dir.clone()), dir)),
        };
        match fetched {
            Ok((how, dir)) => {
                self.fetched.insert(source.to_string(), how);
                Ok(dir)
            }
            Err(e) => {
                self.fetched.insert(source.to_string(), Fetched::Failed);
                Err(e)
            }
        }
    }

    /// Walk the chain (SPEC 2, 2.1): the configured registries first, then
    /// the links in them, each target followed by the links it holds in
    /// turn. `visit` sees every registry reached and stops the walk by
    /// returning something.
    ///
    /// Within one set of registries, every package file is visited before
    /// any link is followed; with an id, links that name it come before
    /// open ones. Each link is followed all the way down before the next,
    /// so whatever an earlier link leads to wins. A link back to a source
    /// already on the way, or deeper than [`MAX_LINK_DEPTH`], is not
    /// followed, and a source that can't be fetched or read is passed over.
    fn walk<T>(
        &mut self,
        how: Walk<'_>,
        visit: &mut dyn FnMut(&Frame, &Docs) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        let mut group = Vec::new();
        for scope in self.scopes.clone() {
            let docs = match read_docs(&scope.dir) {
                Ok(docs) => docs,
                Err(_) if how.lenient => continue,
                Err(e) => return Err(e),
            };
            let name = scope.source.clone().unwrap_or_else(|| scope.dir.to_string_lossy().into_owned());
            let frame = Frame {
                lister: crate::testers::read(&scope.dir),
                scope,
                allow: None,
                testers: false,
                configured: true,
                depth: 0,
                ancestors: vec![name],
            };
            group.push((frame, docs));
        }
        self.walk_group(group, how, visit)
    }

    fn walk_group<T>(
        &mut self,
        group: Vec<(Frame, Docs)>,
        how: Walk<'_>,
        visit: &mut dyn FnMut(&Frame, &Docs) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        for (frame, docs) in &group {
            if let Some(found) = visit(frame, docs)? {
                return Ok(Some(found));
            }
        }

        // A tester-only link is followed only when some password is saved:
        // whether one unlocks a package is known once its file is read,
        // since the password may be the package's own.
        let mut links: Vec<(usize, usize, LinkEntry, Option<Vec<String>>)> = Vec::new();
        for (index, (frame, docs)) in group.iter().enumerate() {
            if frame.depth >= MAX_LINK_DEPTH {
                continue;
            }
            for (_, doc) in docs {
                if doc_kind(doc) != "link" {
                    continue;
                }
                let Ok(link) = serde_json::from_value::<LinkEntry>(doc.clone()) else { continue };
                if link.testers && self.passwords.is_empty() && !how.every_tester_link {
                    continue;
                }
                if frame.ancestors.contains(&link.source) {
                    continue;
                }
                let allow = narrow(&frame.allow, &link.packages);
                if allow.as_ref().is_some_and(Vec::is_empty) {
                    continue; // nothing the outer links allow is listed here
                }
                let rank = match how.id {
                    Some(id) if !allow.as_ref().is_none_or(|a| a.iter().any(|p| p == id)) => continue,
                    Some(id) if link.packages.iter().any(|p| p == id) => index,
                    Some(_) => index + 1000,
                    None => index,
                };
                links.push((rank, index, link, allow));
            }
        }
        links.sort_by_key(|(rank, ..)| *rank);

        for (_, index, link, allow) in links {
            let Ok(dir) = self.fetch_link(&link.source, allow.as_deref()) else { continue };
            let Ok(docs) = read_docs(&dir) else { continue };
            let parent = &group[index].0;
            let mut ancestors = parent.ancestors.clone();
            ancestors.push(link.source.clone());
            // A registry of links speaks for what it holds and links to; a
            // plain mod repo is covered by whoever linked to it.
            let own = if has_links(&docs) { crate::testers::read(&dir) } else { None };
            let child = Frame {
                scope: Scope { dir, source: Some(link.source.clone()), via: parent.chain_for_children() },
                allow,
                testers: parent.testers || link.testers,
                lister: own.or_else(|| parent.lister.clone()),
                configured: false,
                depth: parent.depth + 1,
                ancestors,
            };
            if let Some(found) = self.walk_group(vec![(child, docs)], how, visit)? {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    /// Use the tester passwords the user entered (SPEC 2.3). Each is tried
    /// against the password that covers a package: its own, from its
    /// package file, or else that of the registry listing it. Returns
    /// whether one of them is a configured registry's password; a linked
    /// registry's, or a package's own, only shows once packages are
    /// resolved or listed.
    pub fn unlock_testers(&mut self, passwords: &[String]) -> bool {
        self.passwords = passwords.to_vec();
        self.scopes.iter().any(|scope| {
            crate::testers::read(&scope.dir).is_some_and(|t| passwords.iter().any(|p| t.accepts(p)))
        })
    }

    /// What `password` unlocks here: a registry, configured or linked, and
    /// the mods whose own password it is. Follows the links, tester-only
    /// ones included.
    pub fn unlocks(&mut self, password: &str) -> Result<crate::testers::Unlocks> {
        let saved = std::mem::replace(&mut self.passwords, vec![password.to_string()]);
        let how = Walk { id: None, every_tester_link: false, lenient: false };
        let registry_wide = self.walk(how, &mut |frame, docs| {
            let lists = frame.configured || has_links(docs);
            let accepts = lists && crate::testers::read(&frame.scope.dir).is_some_and(|t| t.accepts(password));
            Ok(accepts.then_some(()))
        });
        let listed = self.list_mods();
        self.passwords = saved;
        let registry_wide = registry_wide?.is_some();
        let mut packages: Vec<String> = listed?
            .into_iter()
            .filter(|m| m.manifest.testers.as_ref().is_some_and(|own| own.accepts(password)))
            .map(|m| m.manifest.id)
            .collect();
        packages.sort();
        Ok(crate::testers::Unlocks { registry_wide, packages })
    }

    /// Whether there is anything here a tester password could unlock: a
    /// registry with a testers file, a tester-only link, or a listed mod
    /// with a password of its own. Linked registries count too.
    pub fn offers_testers(&mut self) -> bool {
        let how = Walk { id: None, every_tester_link: false, lenient: true };
        let gated = self.walk(how, &mut |frame, docs| {
            let lists = frame.configured || has_links(docs);
            let gated = (lists && crate::testers::read(&frame.scope.dir).is_some())
                || docs.iter().any(|(_, doc)| {
                    doc_kind(doc) == "link" && doc.get("testers").and_then(serde_json::Value::as_bool) == Some(true)
                });
            Ok(gated.then_some(()))
        });
        gated.is_ok_and(|g| g.is_some())
            || self.list_mods().is_ok_and(|mods| mods.iter().any(|m| m.manifest.testers.is_some()))
    }

    /// Find a project package (mod/tool/library) by id: full files across
    /// all scopes first, then link files — each followed by fetching the
    /// linked registry and looking again, through the links it holds in
    /// turn (SPEC §2).
    pub fn resolve_project(&mut self, id: &str) -> Result<ResolvedPackage> {
        let passwords = self.passwords.clone();
        let how = Walk { id: Some(id), every_tester_link: false, lenient: false };
        let found = self.walk(how, &mut |frame, docs| {
            if !frame.allows(id) {
                return Ok(None);
            }
            let Some((_, doc)) = docs.iter().find(|(_, doc)| is_project(doc, id)) else { return Ok(None) };
            crate::types::check_manifest_version(doc)?;
            let manifest: ProjectManifest = serde_json::from_value(doc.clone())
                .with_context(|| format!("package \"{id}\" is not a valid project manifest"))?;
            let access = crate::testers::access(manifest.testers.as_ref(), frame.lister.as_ref(), &passwords);
            if frame.testers && access != TesterAccess::Unlocked {
                return Ok(None); // hidden through this link; another may still list it
            }
            let release_source = manifest.source.clone().or_else(|| frame.scope.source.clone());
            Ok(Some(ResolvedPackage { manifest, scope: frame.scope.clone(), release_source, testers: frame.testers, access }))
        })?;
        match found {
            Some(found) => Ok(found),
            None => bail!("{}", crate::t!("core-registry-package-not-found", id = id)),
        }
    }

    /// The repo a package's releases come from, read without the
    /// manifest-version check or the typed parse. For self-update only: a
    /// standalone installer has to find its successor even when its mod's
    /// package file is written for a newer Loadstone, which is exactly
    /// when the user is told to update (SPEC 17).
    pub fn release_source_of(&mut self, id: &str) -> Option<String> {
        let how = Walk { id: Some(id), every_tester_link: true, lenient: true };
        let found = self.walk(how, &mut |frame, docs| {
            if !frame.allows(id) {
                return Ok(None);
            }
            Ok(docs.iter().find(|(_, doc)| is_project(doc, id)).map(|(_, doc)| {
                doc.get("source")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
                    .or_else(|| frame.scope.source.clone())
            }))
        });
        found.ok().flatten().flatten()
    }

    /// Resolve a game id through the chain for a package found in
    /// `innermost`: that scope's directory first, then the registries it
    /// was reached through, then every configured scope in order.
    pub fn resolve_game(&mut self, id: &str, innermost: &Scope) -> Result<GameManifest> {
        let mut dirs: Vec<PathBuf> = innermost.chain().into_iter().map(|s| s.dir).collect();
        dirs.extend(self.scopes.iter().map(|s| s.dir.clone()));
        for dir in dirs {
            for (_, doc) in read_docs(&dir)? {
                if doc_id(&doc) == id && doc_kind(&doc) == "game" {
                    crate::types::check_manifest_version(&doc)?;
                    return serde_json::from_value(doc)
                        .with_context(|| format!("\"{id}\" is not a valid game package"));
                }
            }
        }
        bail!("game package \"{id}\" not found in the scope chain")
    }

    /// Every mod visible through the chain (for manager-mode browsing):
    /// full mod files plus link targets, through linked registries too,
    /// deduplicated by id, innermost wins.
    pub fn list_mods(&mut self) -> Result<Vec<ResolvedPackage>> {
        let passwords = self.passwords.clone();
        let mut seen = std::collections::BTreeSet::new();
        let mut out = Vec::new();
        let mut too_new = Vec::new();
        let how = Walk { id: None, every_tester_link: false, lenient: false };
        self.walk::<()>(how, &mut |frame, docs| {
            for (_, doc) in docs {
                if doc_kind(doc) != "mod" || doc_id(doc).is_empty() {
                    continue;
                }
                let id = doc_id(doc).to_string();
                if !frame.allows(&id) || seen.contains(&id) {
                    continue;
                }
                // Written for a newer Loadstone: not usable, but remembered,
                // never dropped without a word. Through a tester-only link
                // its password can't be trusted to mean what this build
                // thinks, so it stays out of sight altogether.
                if crate::types::check_manifest_version(doc).is_err() {
                    if !frame.testers {
                        seen.insert(id);
                        too_new.push(TooNew::of(doc));
                    }
                    continue;
                }
                let Ok(manifest) = serde_json::from_value::<ProjectManifest>(doc.clone()) else {
                    if frame.configured {
                        seen.insert(id);
                    }
                    continue;
                };
                let access = crate::testers::access(manifest.testers.as_ref(), frame.lister.as_ref(), &passwords);
                if frame.testers && access != TesterAccess::Unlocked {
                    continue; // hidden through this link; another may still list it
                }
                seen.insert(id);
                if manifest.kind == Kind::Mod {
                    let release_source = manifest.source.clone().or_else(|| frame.scope.source.clone());
                    out.push(ResolvedPackage {
                        manifest,
                        scope: frame.scope.clone(),
                        release_source,
                        testers: frame.testers,
                        access,
                    });
                }
            }
            Ok(None)
        })?;
        self.too_new = too_new;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// Maps sources to fixture directories, recording fetch order.
    #[derive(Default)]
    struct FakeFetcher {
        map: BTreeMap<String, PathBuf>,
        fetched: Vec<String>,
        package_fetches: Vec<(String, Vec<String>)>,
    }

    impl RegistryFetcher for FakeFetcher {
        fn fetch(&mut self, source: &str) -> Result<PathBuf> {
            self.fetched.push(source.to_string());
            if !source.starts_with("github:") {
                return Ok(PathBuf::from(source));
            }
            self.map
                .get(source)
                .cloned()
                .with_context(|| format!("unknown source {source}"))
        }

        fn fetch_packages(&mut self, source: &str, wanted: &[String]) -> Result<PathBuf> {
            self.package_fetches.push((source.to_string(), wanted.to_vec()));
            self.fetch(source)
        }
    }

    fn write(dir: &Path, name: &str, doc: serde_json::Value) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(name), serde_json::to_string_pretty(&doc).unwrap()).unwrap();
    }

    #[test]
    fn resolves_through_links_with_chain_scoping() {
        let tmp = tempfile::tempdir().unwrap();
        // The community registry: a link to the mod repo, plus its own copy
        // of the game (outer scope).
        let registry = tmp.path().join("registry");
        write(
            &registry,
            "blindfold.json",
            serde_json::json!({ "kind": "link", "source": "github:me/Blindfold", "packages": ["blindfold"] }),
        );
        write(
            &registry,
            "balatro.json",
            serde_json::json!({ "manifestVersion": 1, "kind": "game", "id": "balatro", "name": "Registry Copy",
                                 "userData": { "windows": "${appData}/Balatro" } }),
        );
        // The mod repo: mod + its own game file (innermost — must win).
        let repo = tmp.path().join("repo");
        write(
            &repo,
            "blindfold.json",
            serde_json::json!({ "manifestVersion": 1, "id": "blindfold", "name": "Blindfold",
                                 "description": "d", "authors": ["a"], "game": "balatro",
                                 "install": [ { "step": "extract-archive",
                                                "routes": [ { "from": "**", "to": "${gameDir}" } ] } ] }),
        );
        write(
            &repo,
            "balatro.json",
            serde_json::json!({ "manifestVersion": 1, "kind": "game", "id": "balatro", "name": "Repo Copy",
                                 "userData": { "windows": "${appData}/Balatro" } }),
        );

        let mut fetcher = FakeFetcher {
            map: BTreeMap::from([("github:me/Blindfold".to_string(), repo.clone())]),
            ..Default::default()
        };
        let mut resolver =
            Resolver::from_sources(&[registry.to_string_lossy().into_owned()], &mut fetcher)
                .unwrap();

        let resolved = resolver.resolve_project("blindfold").unwrap();
        assert_eq!(resolved.manifest.id, "blindfold");
        assert_eq!(resolved.release_source.as_deref(), Some("github:me/Blindfold"));

        // Innermost (the mod repo's own game file) wins over the registry's.
        let game = resolver.resolve_game("balatro", &resolved.scope).unwrap();
        assert_eq!(game.name.get(), "Repo Copy");

        // Full files beat link-following: a tool hosted in the registry
        // resolves without any fetch.
        write(
            &registry,
            "lovely-injector.json",
            serde_json::json!({ "manifestVersion": 1, "kind": "tool", "id": "lovely-injector",
                                 "name": "Lovely", "description": "d", "authors": ["a"],
                                 "source": "github:up/stream",
                                 "install": [ { "step": "extract-archive",
                                                "routes": [ { "from": "version.dll", "to": "${gameDir}/version.dll" } ] } ] }),
        );
        let tool = resolver.resolve_project("lovely-injector").unwrap();
        assert_eq!(tool.release_source.as_deref(), Some("github:up/stream"));

        // Allowlists gate link following.
        assert!(resolver.resolve_project("not-listed").is_err());

        // Allowlisted links went through the targeted fetch so an HTTP
        // fetcher can pull single files instead of the repo zipball.
        drop(resolver);
        assert_eq!(
            fetcher.package_fetches.first(),
            Some(&("github:me/Blindfold".to_string(), vec!["blindfold".to_string()]))
        );
    }

    #[test]
    fn plain_ids_only_in_raw_urls() {
        assert!(is_plain_id("say-the-spire-2"));
        assert!(is_plain_id("lovely_injector.v2"));
        assert!(!is_plain_id(""));
        assert!(!is_plain_id("a/b"));
        assert!(!is_plain_id("..") );
        assert!(!is_plain_id("a..b"));
        assert_eq!(package_path("blindfold"), "loadstone-packages/blindfold.json");
    }

    #[test]
    fn list_mods_dedups_innermost_first() {
        let tmp = tempfile::tempdir().unwrap();
        let inner = tmp.path().join("inner");
        let outer = tmp.path().join("outer");
        let moddoc = |name: &str| {
            serde_json::json!({ "manifestVersion": 1, "id": "blindfold", "name": name,
                                 "description": "d", "authors": ["a"], "game": "balatro",
                                 "install": [ { "step": "extract-archive",
                                                "routes": [ { "from": "**", "to": "${gameDir}" } ] } ] })
        };
        write(&inner, "blindfold.json", moddoc("Inner"));
        write(&outer, "blindfold.json", moddoc("Outer"));
        let mut fetcher = FakeFetcher::default();
        let mut resolver = Resolver::from_sources(
            &[
                inner.to_string_lossy().into_owned(),
                outer.to_string_lossy().into_owned(),
            ],
            &mut fetcher,
        )
        .unwrap();
        let mods = resolver.list_mods().unwrap();
        assert_eq!(mods.len(), 1);
        assert_eq!(mods[0].manifest.name.get(), "Inner");
    }

    // -- Nested links: a registry that links to registries of links. -----

    fn mod_doc(id: &str, game: &str) -> serde_json::Value {
        serde_json::json!({ "manifestVersion": 1, "id": id, "name": id, "description": "d",
                             "authors": ["a"], "game": game, "install": [] })
    }

    fn game_doc(id: &str, name: &str) -> serde_json::Value {
        serde_json::json!({ "manifestVersion": 1, "kind": "game", "id": id, "name": name,
                             "userData": { "windows": "${appData}/G" } })
    }

    fn link(source: &str, packages: &[&str]) -> serde_json::Value {
        serde_json::json!({ "kind": "link", "source": source, "packages": packages })
    }

    /// Fixture directories under one temp root, each mapped to
    /// `github:t/<name>`.
    struct Net {
        tmp: tempfile::TempDir,
        fetcher: FakeFetcher,
    }

    impl Net {
        fn new() -> Self {
            Net { tmp: tempfile::tempdir().unwrap(), fetcher: FakeFetcher::default() }
        }

        /// The directory for `name`; a remote source unless it is "root".
        fn dir(&mut self, name: &str) -> PathBuf {
            let dir = self.tmp.path().join(name);
            std::fs::create_dir_all(&dir).unwrap();
            if name != "root" {
                self.fetcher.map.insert(format!("github:t/{name}"), dir.clone());
            }
            dir
        }

        fn root(&self) -> Vec<String> {
            vec![self.tmp.path().join("root").to_string_lossy().into_owned()]
        }
    }

    fn ids(mods: Vec<ResolvedPackage>) -> Vec<String> {
        mods.into_iter().map(|m| m.manifest.id).collect()
    }

    #[test]
    fn resolves_through_two_levels_of_links() {
        let mut net = Net::new();
        let root = net.dir("root");
        let reg = net.dir("reg");
        let repo = net.dir("repo");
        // The configured registry links openly to a registry of links,
        // which links to the mod repo with an allowlist.
        write(&root, "reg.json", serde_json::json!({ "kind": "link", "source": "github:t/reg" }));
        write(&root, "g.json", game_doc("g", "Root Copy"));
        write(&root, "h.json", game_doc("h", "Root H"));
        write(&reg, "m.json", link("github:t/repo", &["m"]));
        write(&reg, "g.json", game_doc("g", "Reg Copy"));
        write(&repo, "m.json", mod_doc("m", "g"));

        let sources = net.root();
        let mut resolver = Resolver::from_sources(&sources, &mut net.fetcher).unwrap();
        let resolved = resolver.resolve_project("m").unwrap();
        assert_eq!(resolved.release_source.as_deref(), Some("github:t/repo"));
        assert!(!resolved.testers);
        // The chain: the mod repo, then the registry it was reached
        // through; the configured one comes from the resolver.
        let chain: Vec<Option<String>> = resolved.scope.chain().into_iter().map(|s| s.source).collect();
        assert_eq!(chain, vec![Some("github:t/repo".to_string()), Some("github:t/reg".to_string())]);

        // The game resolves in the linked registry before the configured one,
        // and falls through to the configured one when only it has a copy.
        assert_eq!(resolver.resolve_game("g", &resolved.scope).unwrap().name.get(), "Reg Copy");
        assert_eq!(resolver.resolve_game("h", &resolved.scope).unwrap().name.get(), "Root H");
        // The mod repo's own copy wins over both.
        write(&repo, "g.json", game_doc("g", "Repo Copy"));
        assert_eq!(resolver.resolve_game("g", &resolved.scope).unwrap().name.get(), "Repo Copy");

        // Self-update finds the source the same way.
        assert_eq!(resolver.release_source_of("m").as_deref(), Some("github:t/repo"));
        assert!(resolver.resolve_project("other").is_err());
        assert_eq!(resolver.release_source_of("other"), None);
    }

    #[test]
    fn list_mods_spans_two_levels_innermost_first() {
        let mut net = Net::new();
        let root = net.dir("root");
        let reg = net.dir("reg");
        let one = net.dir("one");
        let two = net.dir("two");
        write(&root, "a.json", mod_doc("a", "g"));
        write(&root, "reg.json", serde_json::json!({ "kind": "link", "source": "github:t/reg" }));
        write(&reg, "1.json", link("github:t/one", &[]));
        write(&reg, "2.json", link("github:t/two", &["b"]));
        // "a" again, deeper: the configured registry's copy wins.
        write(&one, "a.json", serde_json::json!({ "manifestVersion": 1, "id": "a", "name": "Deep A",
                                                   "game": "g", "install": [] }));
        write(&one, "c.json", mod_doc("c", "g"));
        write(&two, "b.json", mod_doc("b", "g"));
        write(&two, "x.json", mod_doc("x", "g")); // not on two's allowlist

        let sources = net.root();
        let mut resolver = Resolver::from_sources(&sources, &mut net.fetcher).unwrap();
        let mods = resolver.list_mods().unwrap();
        let a = mods.iter().find(|m| m.manifest.id == "a").unwrap();
        assert_eq!(a.manifest.name.get(), "a");
        assert_eq!(ids(mods), vec!["a", "c", "b"]);
        let b = resolver.resolve_project("b").unwrap();
        assert_eq!(b.scope.via.len(), 1);
        assert!(resolver.resolve_project("x").is_err());
    }

    #[test]
    fn an_outer_allowlist_constrains_every_level_below() {
        let mut net = Net::new();
        let root = net.dir("root");
        let reg = net.dir("reg");
        let open = net.dir("open");
        let named = net.dir("named");
        let other = net.dir("other");
        write(&root, "reg.json", link("github:t/reg", &["b", "c"]));
        // An open inner link: followed, but only for what the outer allows.
        write(&reg, "open.json", link("github:t/open", &[]));
        // An allowlisted inner link: narrowed to the ids both name.
        write(&reg, "named.json", link("github:t/named", &["c", "d"]));
        // An inner link that can provide nothing the outer allows.
        write(&reg, "other.json", link("github:t/other", &["e"]));
        write(&open, "b.json", mod_doc("b", "g"));
        write(&open, "extra.json", mod_doc("extra", "g"));
        write(&named, "c.json", mod_doc("c", "g"));
        write(&named, "d.json", mod_doc("d", "g"));
        write(&other, "e.json", mod_doc("e", "g"));

        let sources = net.root();
        let mut resolver = Resolver::from_sources(&sources, &mut net.fetcher).unwrap();
        // File order within the linked registry: named.json, then open.json.
        assert_eq!(ids(resolver.list_mods().unwrap()), vec!["c", "b"]);
        assert!(resolver.resolve_project("b").is_ok());
        assert!(resolver.resolve_project("c").is_ok());
        for hidden in ["extra", "d", "e"] {
            assert!(resolver.resolve_project(hidden).is_err(), "{hidden} is not on the outer allowlist");
        }
        drop(resolver);
        // The link that can provide nothing allowed is never fetched; the
        // others are fetched for the allowed ids only.
        assert!(!net.fetcher.fetched.iter().any(|s| s == "github:t/other"));
        let wanted = |source: &str| {
            net.fetcher.package_fetches.iter().find(|(s, _)| s == source).map(|(_, w)| w.clone())
        };
        assert_eq!(wanted("github:t/reg"), Some(vec!["b".to_string(), "c".to_string()]));
        assert_eq!(wanted("github:t/open"), Some(vec!["b".to_string(), "c".to_string()]));
        assert_eq!(wanted("github:t/named"), Some(vec!["c".to_string()]));
    }

    #[test]
    fn a_tester_only_link_gates_everything_reached_through_it() {
        let mut net = Net::new();
        let root = net.dir("root");
        let reg = net.dir("reg");
        let repo = net.dir("repo");
        let testers = serde_json::to_value(crate::testers::TestersFile::new("alpha")).unwrap();
        write(&root, "testers.json", testers);
        write(&root, "reg.json", serde_json::json!({ "kind": "link", "source": "github:t/reg", "testers": true }));
        // An ordinary link inside: tester-only all the same, being reached
        // through one, and covered by the outer registry's password since
        // the inner one has none of its own.
        write(&reg, "s.json", link("github:t/repo", &[]));
        write(&repo, "s.json", mod_doc("s", "g"));

        let sources = net.root();
        let mut resolver = Resolver::from_sources(&sources, &mut net.fetcher).unwrap();
        assert!(resolver.offers_testers());
        assert!(resolver.list_mods().unwrap().is_empty());
        assert!(resolver.resolve_project("s").is_err());

        resolver.unlock_testers(&["wrong".to_string()]);
        assert!(resolver.list_mods().unwrap().is_empty());
        assert!(resolver.resolve_project("s").is_err());

        resolver.unlock_testers(&["alpha".to_string()]);
        let mods = resolver.list_mods().unwrap();
        assert_eq!(mods.len(), 1);
        assert!(mods[0].testers);
        assert_eq!(mods[0].access, TesterAccess::Unlocked);
        let s = resolver.resolve_project("s").unwrap();
        assert!(s.testers);
        assert_eq!(s.access, TesterAccess::Unlocked);
        assert!(resolver.unlocks("alpha").unwrap().registry_wide);
        assert!(!resolver.unlocks("wrong").unwrap().any());
    }

    #[test]
    fn a_linked_registrys_own_tester_listings_and_password_count() {
        let mut net = Net::new();
        let root = net.dir("root");
        let reg = net.dir("reg");
        let repo = net.dir("repo");
        write(&root, "reg.json", serde_json::json!({ "kind": "link", "source": "github:t/reg" }));
        let testers = serde_json::to_value(crate::testers::TestersFile::new("inner")).unwrap();
        write(&reg, "testers.json", testers);
        write(&reg, "s.json", serde_json::json!({ "kind": "link", "source": "github:t/repo", "testers": true }));
        write(&repo, "s.json", mod_doc("s", "g"));

        let sources = net.root();
        let mut resolver = Resolver::from_sources(&sources, &mut net.fetcher).unwrap();
        assert!(resolver.offers_testers(), "a tester-only link in a linked registry");
        assert!(resolver.unlocks("inner").unwrap().registry_wide, "the linked registry's password");
        resolver.unlock_testers(&["inner".to_string()]);
        let s = resolver.resolve_project("s").unwrap();
        assert!(s.testers);
        assert_eq!(s.access, TesterAccess::Unlocked);
    }

    #[test]
    fn a_linked_registrys_password_covers_the_package_files_it_holds() {
        let mut net = Net::new();
        let root = net.dir("root");
        let reg = net.dir("reg");
        let repo = net.dir("repo");
        write(&root, "reg.json", serde_json::json!({ "kind": "link", "source": "github:t/reg" }));
        let testers = serde_json::to_value(crate::testers::TestersFile::new("inner")).unwrap();
        write(&reg, "testers.json", testers);
        write(&reg, "held.json", mod_doc("held", "g"));
        write(&reg, "linked.json", serde_json::json!({ "kind": "link", "source": "github:t/repo" }));
        write(&repo, "linked.json", mod_doc("linked", "g"));
        // A plain mod repo's testers file is not a registry's: the mod is
        // covered by the registry that links to it.
        write(&repo, "testers.json", serde_json::to_value(crate::testers::TestersFile::new("repo")).unwrap());

        let sources = net.root();
        let mut resolver = Resolver::from_sources(&sources, &mut net.fetcher).unwrap();
        // The registry's own file and the mod behind its link agree.
        assert_eq!(resolver.resolve_project("held").unwrap().access, TesterAccess::Locked);
        assert_eq!(resolver.resolve_project("linked").unwrap().access, TesterAccess::Locked);
        assert!(resolver.unlocks("inner").unwrap().registry_wide);
        resolver.unlock_testers(&["repo".to_string()]);
        assert_eq!(resolver.resolve_project("linked").unwrap().access, TesterAccess::Locked);
        resolver.unlock_testers(&["inner".to_string()]);
        for id in ["held", "linked"] {
            assert_eq!(resolver.resolve_project(id).unwrap().access, TesterAccess::Unlocked, "{id}");
        }
        for m in resolver.list_mods().unwrap() {
            assert_eq!(m.access, TesterAccess::Unlocked, "{}", m.manifest.id);
        }
    }

    #[test]
    fn a_link_back_to_a_configured_registry_reuses_its_copy() {
        let mut net = Net::new();
        let inner = net.dir("inner");
        let outer = net.dir("outer");
        write(&inner, "m.json", serde_json::json!({ "kind": "link", "source": "github:t/outer", "packages": ["m"] }));
        write(&outer, "m.json", mod_doc("m", "g"));
        write(&outer, "other.json", mod_doc("other", "g"));
        let sources = vec!["github:t/inner".to_string(), "github:t/outer".to_string()];
        let mut resolver = Resolver::from_sources(&sources, &mut net.fetcher).unwrap();
        assert_eq!(ids(resolver.list_mods().unwrap()), vec!["m", "other"]);
        drop(resolver);
        assert_eq!(net.fetcher.fetched.iter().filter(|s| *s == "github:t/outer").count(), 1);
    }

    #[test]
    fn link_cycles_and_failed_fetches_are_passed_over() {
        let mut net = Net::new();
        let root = net.dir("root");
        let a = net.dir("a");
        let b = net.dir("b");
        let repo = net.dir("repo");
        write(&root, "a.json", serde_json::json!({ "kind": "link", "source": "github:t/a" }));
        // a and b link to each other, and a to itself.
        write(&a, "self.json", serde_json::json!({ "kind": "link", "source": "github:t/a" }));
        write(&a, "b.json", serde_json::json!({ "kind": "link", "source": "github:t/b" }));
        // A link that fails to fetch comes first, and hides nothing.
        write(&b, "0-gone.json", serde_json::json!({ "kind": "link", "source": "github:t/gone" }));
        write(&b, "a.json", serde_json::json!({ "kind": "link", "source": "github:t/a" }));
        write(&b, "m.json", serde_json::json!({ "kind": "link", "source": "github:t/repo" }));
        write(&repo, "m.json", mod_doc("m", "g"));

        let sources = net.root();
        let mut resolver = Resolver::from_sources(&sources, &mut net.fetcher).unwrap();
        assert_eq!(ids(resolver.list_mods().unwrap()), vec!["m"]);
        let m = resolver.resolve_project("m").unwrap();
        assert_eq!(m.scope.via.iter().map(|s| s.source.clone().unwrap()).collect::<Vec<_>>(), ["github:t/b", "github:t/a"]);
        assert!(resolver.resolve_project("missing").is_err());
        drop(resolver);
        // Each source was fetched once, however many links lead to it.
        for source in ["github:t/a", "github:t/b", "github:t/repo", "github:t/gone"] {
            assert_eq!(net.fetcher.fetched.iter().filter(|s| *s == source).count(), 1, "{source}");
        }
    }

    #[test]
    fn links_are_followed_to_a_bounded_depth() {
        let mut net = Net::new();
        let root = net.dir("root");
        // root -> r1 -> r2 -> ... -> r10, a mod at each level.
        let mut prev = root;
        for level in 1..=10 {
            let dir = net.dir(&format!("r{level}"));
            write(&prev, "next.json", serde_json::json!({ "kind": "link", "source": format!("github:t/r{level}") }));
            write(&dir, "m.json", mod_doc(&format!("m{level}"), "g"));
            prev = dir;
        }
        let sources = net.root();
        let mut resolver = Resolver::from_sources(&sources, &mut net.fetcher).unwrap();
        assert!(resolver.resolve_project(&format!("m{MAX_LINK_DEPTH}")).is_ok());
        assert!(resolver.resolve_project(&format!("m{}", MAX_LINK_DEPTH + 1)).is_err());
        assert_eq!(resolver.list_mods().unwrap().len(), MAX_LINK_DEPTH);
    }

    fn files(pairs: &[(&str, &str)]) -> Vec<(String, Vec<u8>)> {
        pairs.iter().map(|(n, d)| (n.to_string(), d.as_bytes().to_vec())).collect()
    }

    #[test]
    fn replace_cache_swaps_in_new_files_and_drops_old_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("owner__repo");
        replace_cache(&cache, &files(&[("a.json", "1"), ("b.json", "2")])).unwrap();
        replace_cache(&cache, &files(&[("a.json", "3")])).unwrap();
        assert_eq!(std::fs::read_to_string(cache.join("a.json")).unwrap(), "3");
        assert!(!cache.join("b.json").exists());
        // Nothing left beside it.
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 1);
    }

    #[test]
    fn replace_cache_never_takes_an_unchanged_cache_away_from_a_reader() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("owner__repo");
        let same = files(&[("a.json", "1"), ("b.json", "2")]);
        replace_cache(&cache, &same).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader = {
            let (cache, stop) = (cache.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut reads = 0u32;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    assert_eq!(std::fs::read_dir(&cache).expect("the cache is there").count(), 2);
                    assert_eq!(std::fs::read_to_string(cache.join("b.json")).expect("whole file"), "2");
                    reads += 1;
                }
                reads
            })
        };
        for _ in 0..500 {
            replace_cache(&cache, &same).unwrap();
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(reader.join().unwrap() > 0);
    }

    #[test]
    fn a_snapshot_is_named_by_its_files_and_outlives_a_newer_fetch() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join(SNAPSHOTS);
        let before = files(&[("a.json", "1"), ("b.json", "2")]);
        let first = snapshot(&root, "owner__repo", &before).unwrap();
        // The same files, in any order, are the same snapshot.
        let again = snapshot(&root, "owner__repo", &files(&[("b.json", "2"), ("a.json", "1")])).unwrap();
        assert_eq!(first, again);
        // The registry changes: a new snapshot, and the first still reads as it did.
        let second = snapshot(&root, "owner__repo", &files(&[("a.json", "3")])).unwrap();
        assert_ne!(first, second);
        assert_eq!(std::fs::read_to_string(first.join("a.json")).unwrap(), "1");
        assert_eq!(std::fs::read_dir(&first).unwrap().count(), 2);
        assert_eq!(std::fs::read_to_string(second.join("a.json")).unwrap(), "3");
        assert_eq!(std::fs::read_dir(&second).unwrap().count(), 1);
    }

    #[test]
    fn a_damaged_snapshot_is_not_read() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join(SNAPSHOTS);
        let want = files(&[("a.json", "1")]);
        let dir = snapshot(&root, "owner__repo", &want).unwrap();
        std::fs::write(dir.join("a.json"), "tampered").unwrap();
        let read_from = snapshot(&root, "owner__repo", &want).unwrap();
        assert_ne!(read_from, dir);
        assert_eq!(std::fs::read_to_string(read_from.join("a.json")).unwrap(), "1");
    }

    #[test]
    fn many_fetches_at_once_all_read_what_they_fetched() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join(SNAPSHOTS);
        let cache = tmp.path().join("owner__repo");
        let threads: Vec<_> = (0..8)
            .map(|t| {
                let (root, cache) = (root.clone(), cache.clone());
                std::thread::spawn(move || {
                    for round in 0..100 {
                        // Two versions of the registry, changing under everyone.
                        let body = if (t + round) % 2 == 0 { "old" } else { "new" };
                        let fetched = files(&[("a.json", body), ("b.json", body)]);
                        let _ = replace_cache(&cache, &fetched);
                        let dir = snapshot(&root, "owner__repo", &fetched).unwrap();
                        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
                        assert_eq!(std::fs::read_to_string(dir.join("a.json")).unwrap(), body);
                        assert_eq!(std::fs::read_to_string(dir.join("b.json")).unwrap(), body);
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
    }

    #[test]
    fn only_snapshots_unused_for_a_long_time_are_pruned() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join(SNAPSHOTS);
        let kept = snapshot(&root, "owner__repo", &files(&[("a.json", "1")])).unwrap();
        let stale = snapshot(&root, "owner__repo", &files(&[("a.json", "2")])).unwrap();
        let long_ago = std::time::SystemTime::now() - SNAPSHOT_KEPT - std::time::Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(used_marker(&stale))
            .unwrap()
            .set_modified(long_ago)
            .unwrap();
        prune_snapshots(&root);
        assert!(kept.is_dir());
        assert!(!stale.exists());
        assert!(!used_marker(&stale).exists());
    }
}
