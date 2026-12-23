//! The install engine (SPEC §9–§10): runs step lists against an install
//! context, tracks every write, verifies hashes, and owns uninstall.
//!
//! No printing and no prompting happens here — everything user-facing goes
//! through [`EngineUi`], which the CLI implements over stdin/stdout and the
//! GUI will implement over wx dialogs (marshalled across the cxx bridge).

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{anyhow, bail, Context as _, Result};

use crate::archive;
use crate::context::{resolve_steps, InstallContext};
use crate::journal::Journal;
use crate::jsonedit;
use crate::release::sha256_bytes;
use crate::t;
use crate::track::{remove_tracked_files, InstalledState, StateStore};
use crate::types::{Kind, ProjectManifest, Step};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryChoice {
    Retry,
    Skip,
    Cancel,
}

/// The engine's only channel to a human. Implementations decide how to
/// render each call (terminal lines, wx dialogs, ...).
pub trait EngineUi {
    fn log(&mut self, message: &str);
    fn progress(&mut self, percent: u32);
    fn confirm(&mut self, message: &str) -> bool;
    fn retry_skip_cancel(&mut self, message: &str) -> RetryChoice;
    /// `id` is the pick-directory step's variable id, letting frontends
    /// pre-supply answers (CLI --dir flags, GUI test drivers).
    fn pick_directory(&mut self, id: &str, prompt: &str, suggest: Option<&str>) -> Option<PathBuf>;
    /// Ask the user to pick one of `choices` (an install option, SPEC
    /// 11.1); `default` is preselected. None cancels. Frontends that cannot
    /// ask take the default.
    fn choose(&mut self, _id: &str, _prompt: &str, _choices: &[String], default: usize) -> Option<usize> {
        Some(default)
    }
    /// Put `text` on the clipboard; false when the frontend has none.
    fn copy_to_clipboard(&mut self, _text: &str) -> bool {
        false
    }
}

/// Everything install() needs, resolved by the caller (CLI or GUI):
/// which steps to run, the artifact bytes, and the expected hash.
pub struct InstallPlan<'a> {
    pub manifest: &'a ProjectManifest,
    pub game_id: String,
    pub version: String,
    pub channel: String,
    pub install_steps: &'a [Step],
    pub uninstall_steps: &'a [Step],
    pub user_data_decl: &'a [String],
    /// `cleanupLegacy` paths (unresolved): files a pre-manager installer
    /// left that this install supersedes (SPEC §10).
    pub cleanup_legacy: &'a [String],
    pub artifact: &'a [u8],
    /// The primary artifact's `id`, when it has one, so steps can name it.
    pub artifact_id: Option<&'a str>,
    /// SHA-256 the artifact must match; None only for local/dev sources.
    pub expected_sha256: Option<&'a str>,
    /// Further release artifacts that matched this context and carry an
    /// `id`, for `extract-archive` steps naming them (SPEC 13).
    pub extra_artifacts: &'a [NamedArtifact],
    /// Game files to keep and put back on update and uninstall (SPEC 10.1).
    pub preserve: &'a [crate::types::PreserveEntry],
    /// Tool semantics: keep existing untracked destination files (keep-newer).
    pub keep_existing: bool,
    /// When this is a dependency install, the id of the package needing it.
    pub dependent_of: Option<String>,
    /// Settings schema to freeze into state (and initialize on first install).
    pub settings: Option<&'a crate::types::Settings>,
    /// Actions to freeze into state.
    pub actions: &'a [crate::types::Action],
    /// Launch steps to freeze into state.
    pub launch: &'a [Step],
    /// Branch-zipball installs: strip the archive's single top-level folder
    /// before route matching (SPEC §8).
    pub strip_top_level: bool,
}

/// A downloaded, hash-checked secondary artifact addressed by id.
pub struct NamedArtifact {
    pub id: String,
    pub data: Vec<u8>,
    pub expected_sha256: String,
}

/// The artifacts one step list can extract from: the primary (unnamed
/// `extract-archive`) plus any named extras.
#[derive(Default)]
pub struct Artifacts<'a> {
    pub primary: Option<&'a [u8]>,
    pub named: BTreeMap<&'a str, &'a [u8]>,
}

impl<'a> Artifacts<'a> {
    fn get(&self, id: Option<&str>) -> Result<&'a [u8]> {
        match id {
            None => self.primary.context("extract-archive step but no artifact available"),
            Some(id) => self
                .named
                .get(id)
                .copied()
                .with_context(|| format!("extract-archive names artifact \"{id}\", which this release did not provide for this platform")),
        }
    }
}

pub fn install(
    store: &StateStore,
    ctx: &mut InstallContext,
    plan: &InstallPlan,
    ui: &mut dyn EngineUi,
) -> Result<InstalledState> {
    // 1. Verify the artifact before anything touches disk.
    if let Some(expected) = plan.expected_sha256 {
        let actual = sha256_bytes(plan.artifact);
        if !actual.eq_ignore_ascii_case(expected) {
            bail!(
                "{}",
                t!("engine-hash-mismatch", id = &plan.manifest.id, expected = expected, actual = actual)
            );
        }
        ui.log(&t!("engine-hash-verified"));
    } else {
        ui.log(&t!("engine-hash-none"));
    }
    for extra in plan.extra_artifacts {
        let actual = sha256_bytes(&extra.data);
        if !actual.eq_ignore_ascii_case(&extra.expected_sha256) {
            bail!(
                "{}",
                t!(
                    "engine-hash-mismatch-named",
                    id = &plan.manifest.id,
                    artifact = &extra.id,
                    expected = &extra.expected_sha256,
                    actual = actual,
                )
            );
        }
    }
    let mut artifacts = Artifacts {
        primary: Some(plan.artifact),
        named: plan.extra_artifacts.iter().map(|a| (a.id.as_str(), a.data.as_slice())).collect(),
    };
    if let Some(id) = plan.artifact_id {
        artifacts.named.insert(id, plan.artifact);
    }

    // 2. Finish an earlier install of this package here that never
    //    completed (Loadstone closed mid-install, or a roll back the game
    //    blocked), then keep everything this one changes until it succeeds.
    let journal_dir = store.journal_dir(&plan.game_id, &plan.manifest.id, &ctx.game_dir);
    let journal_stop = journal_stop(store);
    recover_unfinished(&journal_dir, &journal_stop, ui)?;
    let mut journal = Journal::begin(&journal_dir)?;
    // An install whose journal can't be closed is not finished: left open,
    // the journal would be rolled back over it by the next install or
    // uninstall. So it goes back now, like any other failure.
    let installed = install_journaled(store, ctx, plan, &artifacts, &mut journal, ui).and_then(|done| {
        journal.commit(&journal_stop)?;
        Ok(done)
    });
    match installed {
        Ok((mut state, settled)) => {
            // An adopted original that can't go back yet joins the record,
            // so the next update or uninstall puts it back.
            let deferred = settled.finish(&backup_roots(store, &roots_of(ctx)), ui);
            if !deferred.is_empty() {
                state.originals.extend(deferred);
                if let Err(e) = store.save(&state) {
                    ui.log(&t!("engine-warning-record-originals", error = format!("{e:#}")));
                }
            }
            Ok(state)
        }
        Err(e) => {
            // Every folder goes back as it was: the files this install
            // wrote go, and the ones it replaced or deleted (the previous
            // version, a copy placed without Loadstone, kept originals, the
            // install record) come back.
            ui.log(&t!("engine-install-failed-rolling-back"));
            match journal.roll_back(&journal_stop) {
                Ok(()) => Err(e),
                Err(undo) => Err(anyhow!("{e:#}\n{undo:#}")),
            }
        }
    }
}

/// Everything an install changes on disk, each change kept in `journal`
/// first so a failure anywhere here can be undone whole.
fn install_journaled(
    store: &StateStore,
    ctx: &mut InstallContext,
    plan: &InstallPlan,
    artifacts: &Artifacts,
    journal: &mut Journal,
    ui: &mut dyn EngineUi,
) -> Result<(InstalledState, crate::originals::Settled)> {
    // The install record is replaced or created below; a failure puts the
    // previous one back.
    journal.before_write(&store.record_path(&plan.game_id, &plan.manifest.id, &ctx.game_dir))?;

    // 3. An older version's tracked files go first, so updates never leave
    //    stale files behind.
    let prior = store.load(&plan.game_id, &plan.manifest.id, &ctx.game_dir)?;
    let prior_dependents = prior.as_ref().map(|p| p.dependents.clone()).unwrap_or_default();
    if let Some(prior) = &prior {
        refuse_links_over(&prior.files, &prior.roots)?;
        refuse_links_over(&original_paths(prior), &prior.roots)?;
        ui.log(&t!("engine-removing-previous", version = &prior.version, count = prior.files.len()));
        let errors = journal.remove_files(&prior.files, &roots_of(ctx))?;
        for e in &errors {
            ui.log(&t!("engine-warning", message = e));
        }
        // The previous version's replaced game files go back to their
        // originals; this version keeps them afresh below.
        restore_originals(store, prior, journal, ui)?;
        // The previous record stays until the new one replaces it below:
        // if Loadstone is closed before then, the mod still shows as
        // installed, and updating or uninstalling it finishes the journal.
    }

    // 3b. Files a pre-manager installer left behind. Run on every install,
    //     not just the first managed one, so installs made before the
    //     manager honoured cleanupLegacy get cleaned on their next update.
    let cleanup_legacy_paths = plan
        .cleanup_legacy
        .iter()
        .map(|raw| ctx.resolve_path(raw))
        .collect::<Result<Vec<_>>>()?;
    remove_legacy_paths(store, ctx, &plan.game_id, &plan.manifest.id, &cleanup_legacy_paths, journal, ui);

    // 4. Keep the originals of game files this package replaces and run the
    //    steps, tracking every write.
    let backup_dir = store.originals_dir(&plan.game_id, &plan.manifest.id, &ctx.game_dir);
    let pending = crate::originals::back_up(ctx, plan.preserve, &backup_dir, journal, ui)?;
    let mut written = Vec::new();
    run_steps_inner(
        ctx,
        plan.install_steps,
        artifacts,
        plan.keep_existing,
        plan.strip_top_level,
        &mut written,
        journal,
        ui,
    )?;
    let mut settled = crate::originals::settle(&pending, &written)?;

    // 4b. Settings: freeze the schema; on a fresh install (or a missing
    //     storage file) materialize values, prompting for promptOnInstall
    //     booleans. An existing file is the user's — leave it alone.
    let settings_file = match plan.settings {
        Some(settings) => {
            let path = ctx.resolve_path(&settings.storage.file)?;
            if !path.exists() {
                initialize_settings(ctx, settings, prior.is_none(), &path, journal, ui)?;
            }
            Some(path)
        }
        None => None,
    };

    // 5. Record state, with uninstall data pre-resolved so removal never
    //    needs manifests or token resolution again.
    let state = InstalledState {
        id: plan.manifest.id.clone(),
        kind: match plan.manifest.kind {
            Kind::Tool => "tool",
            Kind::Library => "library",
            _ => "mod",
        }
        .to_string(),
        version: plan.version.clone(),
        channel: plan.channel.clone(),
        game: plan.game_id.clone(),
        files: std::mem::take(&mut settled.files),
        originals: std::mem::take(&mut settled.originals),
        uninstall_steps: resolve_steps(ctx, plan.uninstall_steps)?,
        user_data_paths: plan
            .user_data_decl
            .iter()
            .map(|raw| ctx.resolve_path(raw))
            .collect::<Result<Vec<_>>>()?,
        cleanup_legacy_paths,
        dependencies: plan.manifest.dependencies.iter().map(|d| d.id.clone()).collect(),
        dependents: match &plan.dependent_of {
            Some(d) => {
                let mut deps = prior_dependents;
                if !deps.contains(d) {
                    deps.push(d.clone());
                }
                deps
            }
            None => prior_dependents,
        },
        roots: roots_of(ctx),
        game_dir: ctx.game_dir.clone(),
        user_data: ctx.user_data.clone(),
        distribution: ctx.distribution.clone(),
        game_paths: ctx.game_paths.clone(),
        settings: plan.settings.cloned(),
        settings_file,
        actions: plan.actions.to_vec(),
        launch: plan.launch.to_vec(),
        steam_app_id: ctx.steam_app_id.clone(),
        options: ctx.options.clone(),
    };
    store.save(&state)?;
    Ok((state, settled))
}

/// Where emptied journal folders stop being pruned: the folder holding the
/// journals goes too once nothing is in it.
fn journal_stop(store: &StateStore) -> PathBuf {
    let base = store.journal_base();
    base.parent().map(PathBuf::from).unwrap_or(base)
}

/// Roll back a journal an earlier operation on this package left behind,
/// saying so first. Fails when something still can't be put back.
fn recover_unfinished(dir: &std::path::Path, stop: &std::path::Path, ui: &mut dyn EngineUi) -> Result<bool> {
    if Journal::is_pending(dir) {
        ui.log(&t!("engine-unfinished-install"));
    }
    Journal::recover(dir, stop)
}

/// Settle the value of every declared install option (SPEC 11.1): an
/// explicit value (CLI flag) wins; otherwise the previous install's value
/// is kept unless `ask` is set; otherwise the user is asked, with the
/// previous value (or the declared default) preselected. Unknown ids and
/// values are errors; None from the frontend cancels.
pub fn resolve_options(
    declared: &[crate::types::InstallOption],
    explicit: &BTreeMap<String, String>,
    prior: Option<&BTreeMap<String, String>>,
    ask: bool,
    ui: &mut dyn EngineUi,
) -> Result<BTreeMap<String, String>> {
    for id in explicit.keys() {
        if !declared.iter().any(|o| &o.id == id) {
            let known: Vec<&str> = declared.iter().map(|o| o.id.as_str()).collect();
            if known.is_empty() {
                bail!("{}", t!("engine-option-unknown-none", id = id));
            }
            bail!("{}", t!("engine-option-unknown", id = id, options = known.join(", ")));
        }
    }
    let mut values = BTreeMap::new();
    for option in declared {
        let position = |v: &str| option.choices.iter().position(|c| c.value == v);
        if let Some(value) = explicit.get(&option.id) {
            if position(value).is_none() {
                let allowed: Vec<&str> = option.choices.iter().map(|c| c.value.as_str()).collect();
                bail!(
                    "{}",
                    t!("engine-option-bad-choice", value = value, option = &option.id, choices = allowed.join(", "))
                );
            }
            values.insert(option.id.clone(), value.clone());
            continue;
        }
        let previous = prior.and_then(|p| p.get(&option.id)).and_then(|v| position(v));
        if let (Some(i), false) = (previous, ask) {
            values.insert(option.id.clone(), option.choices[i].value.clone());
            continue;
        }
        let mut prompt = option.label.get().to_string();
        if let Some(desc) = &option.description {
            prompt.push('\n');
            prompt.push_str(desc.get());
        }
        let labels: Vec<String> = option
            .choices
            .iter()
            .map(|c| match &c.description {
                Some(d) => t!("engine-option-choice-described", label = &c.label, description = d),
                None => c.label.get().to_string(),
            })
            .collect();
        let preselect = previous.unwrap_or_else(|| option.default_index());
        let picked = ui
            .choose(&option.id, &prompt, &labels, preselect)
            .with_context(|| t!("engine-option-cancelled"))?;
        let choice = option.choices.get(picked).context("the frontend picked a choice that does not exist")?;
        ui.log(&t!("engine-option-chosen", option = &option.label, choice = &choice.label));
        values.insert(option.id.clone(), choice.value.clone());
    }
    Ok(values)
}

/// Write the settings storage file from schema defaults, asking the user the
/// promptOnInstall booleans on a fresh install. Non-boolean prompts fall back
/// to their defaults with a note (the settings command changes them later).
fn initialize_settings(
    ctx: &InstallContext,
    settings: &crate::types::Settings,
    fresh: bool,
    path: &PathBuf,
    journal: &mut Journal,
    ui: &mut dyn EngineUi,
) -> Result<()> {
    use crate::types::SettingType;
    let mut values = serde_json::Map::new();
    for entry in &settings.entries {
        let mut value = entry.default.clone().unwrap_or(serde_json::Value::Null);
        if fresh && entry.prompt_on_install {
            if entry.entry_type == SettingType::Boolean {
                let mut message = entry.label.get().to_string();
                if let Some(desc) = &entry.description {
                    message.push('\n');
                    message.push_str(desc.get());
                }
                value = serde_json::Value::Bool(ui.confirm(&message));
            } else {
                ui.log(&t!("engine-setting-default", label = &entry.label));
            }
        }
        values.insert(entry.id.clone(), value);
    }
    ctx.check_write_allowed(path)?;
    journal.before_write(path)?;
    std::fs::write(path, serde_json::to_string_pretty(&serde_json::Value::Object(values))?)
        .with_context(|| format!("failed to write {}", path.display()))?;
    ui.log(&t!("engine-settings-written", path = path.display().to_string()));
    Ok(())
}

/// Rebuild an install context from recorded state (offline; no manifests).
pub fn context_from_state(state: &InstalledState) -> InstallContext {
    InstallContext {
        platform: crate::context::current_platform().to_string(),
        arch: crate::context::current_arch().to_string(),
        distribution: state.distribution.clone(),
        game_dir: state.game_dir.clone(),
        user_data: state.user_data.clone(),
        game_paths: state.game_paths.clone(),
        vars: Default::default(),
        answers: Default::default(),
        steam_app_id: state.steam_app_id.clone(),
        options: state.options.clone(),
    }
}

/// Run one of the package's declared actions, tracking any files it writes.
pub fn run_action(
    store: &StateStore,
    state: &InstalledState,
    action_id: &str,
    ui: &mut dyn EngineUi,
) -> Result<()> {
    let action = state
        .actions
        .iter()
        .find(|a| a.id == action_id)
        .with_context(|| {
            let available: Vec<&str> = state.actions.iter().map(|a| a.id.as_str()).collect();
            if available.is_empty() {
                t!("engine-action-unknown-none", action = action_id, id = &state.id)
            } else {
                t!("engine-action-unknown", action = action_id, id = &state.id, available = available.join(", "))
            }
        })?;
    let mut ctx = context_from_state(state);
    if let Some(cond) = &action.enabled_when {
        if !ctx.condition_matches(cond)? {
            bail!("{}", t!("engine-action-unavailable", label = &action.label));
        }
    }
    ui.log(&t!("engine-action-running", label = &action.label));
    let mut written = Vec::new();
    let result = run_steps(&mut ctx, &action.steps, &Artifacts::default(), false, &mut written, ui);
    if !written.is_empty() {
        let mut updated = state.clone();
        updated.files.extend(written);
        store.save(&updated)?;
    }
    result?;
    ui.log(&t!("engine-action-finished", label = &action.label));
    Ok(())
}

/// Start the game with this package loaded, using the launch steps frozen
/// at install time (SPEC 5). Launch steps write nothing; anything they do
/// write is still tracked so uninstall stays complete.
pub fn launch(store: &StateStore, state: &InstalledState, ui: &mut dyn EngineUi) -> Result<()> {
    if state.launch.is_empty() {
        bail!("{}", t!("engine-no-launch-steps", id = &state.id));
    }
    let mut ctx = context_from_state(state);
    let mut written = Vec::new();
    let result = run_steps(&mut ctx, &state.launch, &Artifacts::default(), false, &mut written, ui);
    if !written.is_empty() {
        let mut updated = state.clone();
        updated.files.extend(written);
        store.save(&updated)?;
    }
    result
}

fn original_paths(state: &InstalledState) -> Vec<PathBuf> {
    state.originals.iter().map(|o| o.path.clone()).collect()
}

/// Refuse to delete tracked files that now sit behind a symlink or junction:
/// a deploy-script link means those "files" are really a developer's working
/// copy.
fn refuse_links_over(files: &[PathBuf], roots: &[PathBuf]) -> Result<()> {
    let mut parents: Vec<&std::path::Path> = files.iter().filter_map(|f| f.parent()).collect();
    parents.sort();
    parents.dedup();
    for parent in parents {
        if let Some(link) = crate::context::find_link_ancestor(parent, roots) {
            bail!("{}", t!("engine-link-refused", link = link.display().to_string()));
        }
    }
    Ok(())
}

/// Delete `cleanupLegacy` paths (already resolved). Best effort: a path
/// that is missing, outside the game's folders, a root itself, reached
/// through a link, or holding a file another installed package tracks is
/// skipped, and failures are logged rather than failing the operation.
fn remove_legacy_paths(
    store: &StateStore,
    ctx: &InstallContext,
    game_id: &str,
    self_id: &str,
    paths: &[PathBuf],
    journal: &mut Journal,
    ui: &mut dyn EngineUi,
) {
    if paths.is_empty() {
        return;
    }
    let roots = roots_of(ctx);
    // Another package's files are its own, even when a legacy installer
    // once put the same file there (two mods both shipping Tolk.dll).
    let others: Vec<PathBuf> = store
        .list(game_id)
        .unwrap_or_default()
        .into_iter()
        .filter(|s| s.id != self_id && s.game_dir == ctx.game_dir)
        .flat_map(|s| s.files)
        .collect();
    for path in paths {
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            continue; // already gone
        };
        if !ctx.is_under_allowed_root(path) || roots.iter().any(|r| r == path) {
            ui.log(&t!("engine-legacy-outside", path = path.display().to_string()));
            continue;
        }
        if crate::context::find_link_ancestor(path.parent().unwrap_or(path), &roots).is_some() {
            ui.log(&t!("engine-legacy-link", path = path.display().to_string()));
            continue;
        }
        if others.iter().any(|f| f.starts_with(path)) {
            ui.log(&t!("engine-legacy-shared", path = path.display().to_string()));
            continue;
        }
        let result = if meta.is_dir() { journal.remove_tree(path) } else { journal.remove_file(path) };
        match result {
            Ok(()) => ui.log(&t!("engine-legacy-removed", path = path.display().to_string())),
            Err(e) => ui.log(&t!(
                "engine-legacy-remove-failed",
                path = path.display().to_string(),
                error = format!("{e:#}")
            )),
        }
    }
}

/// Stop roots for pruning emptied backup folders: the package's roots and
/// the state store (backups without an `as` path live under it).
fn backup_roots(store: &StateStore, roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut all = roots.to_vec();
    all.push(store.root().to_path_buf());
    all
}

/// Put back a recorded install's replaced game files. When some can't be,
/// the record is kept holding just those (its files are already gone), so
/// a retry can finish the job, and the error says which.
fn restore_originals(
    store: &StateStore,
    state: &InstalledState,
    journal: &mut Journal,
    ui: &mut dyn EngineUi,
) -> Result<()> {
    if state.originals.is_empty() {
        return Ok(());
    }
    let failed = crate::originals::restore(&state.originals, &backup_roots(store, &state.roots), journal, ui);
    if failed.is_empty() {
        return Ok(());
    }
    let mut kept = state.clone();
    kept.files.clear();
    kept.originals = failed.iter().map(|(o, _)| o.clone()).collect();
    store.save(&kept)?;
    let reasons: Vec<String> = failed.into_iter().map(|(_, reason)| reason).collect();
    bail!("{}\n{}", t!("engine-restore-failed", count = reasons.len()), reasons.join("\n"))
}

fn roots_of(ctx: &InstallContext) -> Vec<PathBuf> {
    let mut roots = vec![ctx.game_dir.clone(), ctx.user_data.clone()];
    roots.extend(ctx.game_paths.values().cloned());
    roots
}

/// Execute one step list. `artifact` feeds extract-archive; `written`
/// accumulates every file created.
pub fn run_steps(
    ctx: &mut InstallContext,
    steps: &[Step],
    artifacts: &Artifacts,
    keep_existing: bool,
    written: &mut Vec<PathBuf>,
    ui: &mut dyn EngineUi,
) -> Result<()> {
    run_steps_inner(ctx, steps, artifacts, keep_existing, false, written, &mut Journal::untracked(), ui)
}

/// `journal` keeps what each step replaces or deletes, so a failed install
/// can put it back (SPEC 10); other step lists pass an untracked one.
#[allow(clippy::too_many_arguments)]
fn run_steps_inner(
    ctx: &mut InstallContext,
    steps: &[Step],
    artifacts: &Artifacts,
    keep_existing: bool,
    strip_top_level: bool,
    written: &mut Vec<PathBuf>,
    journal: &mut Journal,
    ui: &mut dyn EngineUi,
) -> Result<()> {
    'steps: for step in steps {
        // Conditional skip.
        if let Some(cond) = &step.common().when {
            if !ctx.condition_matches(cond)? {
                continue;
            }
        }
        // Retryable precondition.
        if let Some(req) = &step.common().requires {
            loop {
                if ctx.condition_matches(&req.condition)? {
                    break;
                }
                let message = req.on_missing.as_ref().map(|m| m.get().to_string()).unwrap_or_else(|| {
                    match &req.condition.file_exists {
                        Some(path) => t!("engine-required-file-missing", path = path),
                        None => t!("engine-requirement-not-met", step = step.name()),
                    }
                });
                if !req.retryable {
                    bail!("{message}");
                }
                match ui.retry_skip_cancel(&message) {
                    RetryChoice::Retry => continue,
                    RetryChoice::Skip => {
                        ui.log(&t!("engine-step-skipped", step = step.name()));
                        continue 'steps;
                    }
                    RetryChoice::Cancel => bail!("{}", t!("engine-cancelled-at-step", step = step.name())),
                }
            }
        }

        match step {
            Step::ExtractArchive { routes, artifact, .. } => {
                let data = artifacts.get(artifact.as_deref())?;
                ui.log(&t!("engine-extracting"));
                let mut outcome = archive::ExtractOutcome::default();
                let result =
                    archive::extract_into(ctx, data, routes, keep_existing, strip_top_level, journal, &mut outcome);
                // Tracked even when an entry failed, so what was placed
                // before it is not forgotten.
                let placed = outcome.written.len();
                written.append(&mut outcome.written);
                result?;
                ui.log(&t!("engine-placed-files", count = placed));
                for kept in &outcome.kept_existing {
                    ui.log(&t!("engine-kept-existing", path = kept.display().to_string()));
                }
            }
            Step::CopyFiles { from, to, .. } => {
                let sources = ctx.glob_matches(from)?;
                if sources.is_empty() {
                    bail!("copy-files: nothing matches {from}");
                }
                let wildcard = from.contains('*') || from.contains('?');
                for src in sources {
                    let dest = if wildcard {
                        let dir = ctx.resolve_path(to)?;
                        dir.join(src.file_name().context("source has no file name")?)
                    } else {
                        ctx.resolve_path(to)?
                    };
                    ctx.check_write_allowed(&dest)?;
                    let existed = std::fs::symlink_metadata(&dest).is_ok();
                    journal.before_write(&dest)?;
                    let copied = std::fs::copy(&src, &dest);
                    // A file this copy created is tracked even when it was
                    // cut short. One already there that could not be
                    // replaced is not the package's to remove later.
                    if copied.is_ok() || !existed {
                        written.push(dest.clone());
                    }
                    copied.with_context(|| format!("failed to copy {} to {}", src.display(), dest.display()))?;
                }
            }
            Step::EnsureDirs { paths, .. } => {
                for raw in paths {
                    let dir = ctx.resolve_path(raw)?;
                    ctx.check_write_allowed(&dir)?;
                    journal.create_dirs(&dir)?;
                }
            }
            Step::EditJson { file, create_if_missing, ops, .. } => {
                let matches = ctx.glob_matches(file)?;
                if matches.is_empty() {
                    let has_wildcard = file.contains('*') || file.contains('?');
                    if *create_if_missing && !has_wildcard {
                        let path = ctx.resolve_path(file)?;
                        ctx.check_write_allowed(&path)?;
                        journal.before_write(&path)?;
                        jsonedit::apply_ops(&path, true, ops)?;
                        ui.log(&t!("engine-file-created", path = path.display().to_string()));
                    } else {
                        bail!("edit-json: no file matches {file}");
                    }
                } else {
                    for path in matches {
                        ctx.check_write_allowed(&path)?;
                        journal.before_write(&path)?;
                        jsonedit::apply_ops(&path, *create_if_missing, ops)?;
                        ui.log(&t!("engine-file-updated", path = path.display().to_string()));
                    }
                }
            }
            Step::EditIni { file, create_if_missing, ops, .. } => {
                let mut matches = ctx.glob_matches(file)?;
                if matches.is_empty() {
                    let has_wildcard = file.contains('*') || file.contains('?');
                    if *create_if_missing && !has_wildcard {
                        matches.push(ctx.resolve_path(file)?);
                    } else {
                        bail!("edit-ini: no file matches {file}");
                    }
                }
                for path in matches {
                    ctx.check_write_allowed(&path)?;
                    journal.before_write(&path)?;
                    if crate::ini::apply_ops(&path, *create_if_missing, ops)? {
                        ui.log(&t!("engine-file-updated", path = path.display().to_string()));
                    }
                }
            }
            Step::EditXml { file, ops, .. } => {
                let matches = ctx.glob_matches(file)?;
                if matches.is_empty() {
                    bail!("edit-xml: no file matches {file}");
                }
                for path in matches {
                    ctx.check_write_allowed(&path)?;
                    journal.before_write(&path)?;
                    if crate::xmledit::apply_ops(&path, ops)? {
                        ui.log(&t!("engine-file-updated", path = path.display().to_string()));
                    }
                }
            }
            Step::DeleteFiles { paths, .. } => {
                let mut files = Vec::new();
                let mut dirs = Vec::new();
                for raw in paths {
                    for path in ctx.glob_matches(raw)? {
                        if path.is_file() {
                            files.push(path);
                        } else if path.is_dir() {
                            dirs.push(path);
                        }
                    }
                }
                let roots = roots_of(ctx);
                for e in journal.remove_files(&files, &roots)? {
                    ui.log(&t!("engine-warning", message = e));
                }
                // A matched directory goes too once it is empty (a loader's
                // bare folder an archive created but no file filled).
                journal.prune_empty_dirs(dirs, &roots);
            }
            Step::PickDirectory { id, prompt, suggest, .. } => {
                match ui.pick_directory(id, prompt.get(), suggest.as_deref()) {
                    Some(dir) => {
                        ctx.vars.insert(id.clone(), dir);
                    }
                    None => bail!("{}", t!("engine-directory-cancelled", prompt = prompt)),
                }
            }
            Step::Expect { checks, .. } => {
                for check in checks {
                    if !ctx.condition_matches(&check.condition)? {
                        bail!("{}", check.message);
                    }
                }
            }
            Step::Ask { id, prompt, choices, default, .. } => {
                let question = ctx.substitute(prompt.get())?;
                let answer = if choices.is_empty() {
                    if ui.confirm(&question) { "yes" } else { "no" }.to_string()
                } else {
                    let labels: Vec<String> = choices.iter().map(|c| c.label.get().to_string()).collect();
                    let preselected = default
                        .as_deref()
                        .and_then(|d| choices.iter().position(|c| c.value == d))
                        .unwrap_or(0);
                    let picked = ui
                        .choose(id, &question, &labels, preselected)
                        .with_context(|| t!("engine-option-cancelled"))?;
                    choices.get(picked).with_context(|| t!("engine-option-cancelled"))?.value.clone()
                };
                ctx.answers.insert(id.clone(), answer);
            }
            Step::Notice { message, clipboard, .. } => {
                // Informational only: a follow-up the user has to do by hand
                // (set Steam launch options, restart the game). It lands in
                // the activity log, which every frontend reads out.
                ui.log(&ctx.substitute(message.get())?);
                if let Some(text) = clipboard {
                    let text = ctx.substitute(text)?;
                    // Without a clipboard the text still reaches the log, so
                    // the user can copy it by hand.
                    if ui.copy_to_clipboard(&text) {
                        ui.log(&t!("engine-copied-to-clipboard", text = &text));
                    } else {
                        ui.log(&text);
                    }
                }
            }
            Step::MergeUniversalBinary { inputs, output, .. } => {
                let mut blobs = Vec::with_capacity(inputs.len());
                let mut input_paths = Vec::with_capacity(inputs.len());
                for raw in inputs {
                    let path = ctx.resolve_path(raw)?;
                    blobs.push(std::fs::read(&path).with_context(|| {
                        format!("merge-universal-binary: cannot read {}", path.display())
                    })?);
                    input_paths.push(path);
                }
                let dest = ctx.resolve_path(output)?;
                ctx.check_write_allowed(&dest)?;
                let fat = crate::macho::merge(&blobs)?;
                // The thin inputs were only ever intermediates: drop them
                // and their tracking either way.
                for p in &input_paths {
                    let _ = journal.remove_file(p);
                    written.retain(|w| w != p);
                }
                // A tool's keep-newer policy applies to the merged output
                // exactly as it does to an extracted file: an untracked
                // copy already in place (another manager's, or newer) is
                // left alone.
                if keep_existing && dest.exists() && !written.contains(&dest) {
                    ui.log(&t!("engine-kept-existing", path = dest.display().to_string()));
                } else {
                    journal.before_write(&dest)?;
                    std::fs::write(&dest, &fat)
                        .with_context(|| format!("failed to write {}", dest.display()))?;
                    written.push(dest.clone());
                    ui.log(&t!(
                        "engine-merged-architectures",
                        count = inputs.len(),
                        file = dest.file_name().unwrap_or_default().to_string_lossy().into_owned()
                    ));
                }
            }
            Step::Run { program, args, cwd, env, .. } => {
                let exe = ctx.resolve_path(program)?;
                ctx.check_run_allowed(&exe)?;
                if !exe.is_file() {
                    bail!("{}", t!("engine-program-missing", path = exe.display().to_string()));
                }
                let mut cmd = std::process::Command::new(&exe);
                for a in args {
                    cmd.arg(ctx.substitute(a)?);
                }
                cmd.current_dir(match cwd {
                    Some(c) => ctx.resolve_path(c)?,
                    None => exe.parent().map(|p| p.to_path_buf()).unwrap_or_default(),
                });
                for (k, v) in env {
                    cmd.env(k, ctx.substitute(v)?);
                }
                // Detached: the game outlives this process, and a manager
                // window must not hang on it.
                cmd.stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null());
                cmd.spawn()
                    .with_context(|| t!("engine-program-start-failed", path = exe.display().to_string()))?;
                ui.log(&t!("engine-program-started", path = exe.display().to_string()));
            }
            Step::OpenUrl { url, .. } => {
                let url = ctx.substitute(url)?;
                if !is_launcher_url(&url) {
                    bail!(
                        "open-url only accepts store launcher URLs ({}); got {url}",
                        LAUNCH_URL_SCHEMES.join(", ")
                    );
                }
                open_url(&url)?;
                ui.log(&t!("engine-url-opened", url = &url));
            }
        }
    }
    Ok(())
}

/// URL schemes an `open-url` step may hand to the OS: the store launchers
/// Loadstone knows as distributions (SPEC 3), so a manifest can start the
/// game through whichever store owns it and nothing else.
pub const LAUNCH_URL_SCHEMES: &[&str] = &[
    "steam://",                   // Steam: steam://rungameid/<appId>
    "com.epicgames.launcher://",  // Epic: com.epicgames.launcher://apps/<name>?action=launch&silent=true
    "goggalaxy://",               // GOG Galaxy: goggalaxy://openGameView/<productId>
    "itch://",                    // itch app: itch://library or itch://games/<id>
    "ms-xbl-",                    // Xbox app deep links (Game Pass)
];

pub fn is_launcher_url(url: &str) -> bool {
    LAUNCH_URL_SCHEMES.iter().any(|scheme| url.starts_with(scheme))
}

/// Hand a URL to the OS's default handler without a console window.
fn open_url(url: &str) -> Result<()> {
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = std::process::Command::new("rundll32");
        c.args(["url.dll,FileProtocolHandler", url]);
        c
    };
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = std::process::Command::new("open");
        c.arg(url);
        c
    };
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    let mut cmd = {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(url);
        c
    };
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    cmd.spawn().with_context(|| t!("engine-url-open-failed", url = url))?;
    Ok(())
}

/// Uninstall from recorded state alone: tracked files, then the pre-resolved
/// uninstall steps, then (optionally) the user-data purge.
pub fn uninstall(
    store: &StateStore,
    state: &InstalledState,
    purge_user_data: Option<bool>,
    ui: &mut dyn EngineUi,
) -> Result<()> {
    // An install of this package that never finished goes back first; the
    // record it leaves is the one to uninstall.
    let journal_dir = store.journal_dir(&state.game, &state.id, &state.game_dir);
    let recovered;
    let state = if recover_unfinished(&journal_dir, &journal_stop(store), ui)? {
        match store.load(&state.game, &state.id, &state.game_dir)? {
            Some(s) => {
                recovered = s;
                &recovered
            }
            None => return Ok(()),
        }
    } else {
        state
    };
    if state.kind == "tool" && !state.dependents.is_empty() {
        bail!("{}", t!("engine-still-needed", id = &state.id, dependents = state.dependents.join(", ")));
    }

    refuse_links_over(&state.files, &state.roots)?;
    refuse_links_over(&original_paths(state), &state.roots)?;
    ui.log(&t!("engine-removing-files", count = state.files.len()));
    let errors = remove_tracked_files(&state.files, &state.roots);
    for e in &errors {
        ui.log(&t!("engine-warning", message = e));
    }
    restore_originals(store, state, &mut Journal::untracked(), ui)?;

    if !state.cleanup_legacy_paths.is_empty() {
        let ctx = context_from_state(state);
        let paths = &state.cleanup_legacy_paths;
        remove_legacy_paths(store, &ctx, &state.game, &state.id, paths, &mut Journal::untracked(), ui);
    }

    if !state.uninstall_steps.is_empty() {
        // Steps were pre-resolved at install time.
        let mut ctx = context_from_state(state);
        let mut scratch = Vec::new();
        run_steps(&mut ctx, &state.uninstall_steps, &Artifacts::default(), false, &mut scratch, ui)?;
    }

    if !state.user_data_paths.is_empty() {
        let purge = match purge_user_data {
            Some(v) => v,
            None => ui.confirm(&t!("engine-purge-question")),
        };
        if purge {
            let mut files = Vec::new();
            for path in &state.user_data_paths {
                if path.is_file() {
                    files.push(path.clone());
                } else if path.is_dir() {
                    let _ = std::fs::remove_dir_all(path);
                }
            }
            for e in remove_tracked_files(&files, &state.roots) {
                ui.log(&t!("engine-warning", message = e));
            }
            ui.log(&t!("engine-purge-done"));
        }
    }

    store.remove(&state.game, &state.id, &state.game_dir)?;
    Ok(())
}
