//! A failed install leaves every folder as it found it (SPEC 10): the game
//! folder, the user-data folder, and the manager's own state, compared byte
//! for byte (and read-only flag for flag) before and after. Covers fresh
//! installs, updates of a recorded install, and installs over a copy placed
//! without Loadstone, failing during extraction, at an `expect` check, and
//! after `delete-files`, `cleanupLegacy`, edits, settings, and preserved
//! originals; and a roll back the game blocks, finished on the next try.

use std::collections::BTreeMap;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};

use anyhow::Result;
use loadstone_core::context::InstallContext;
use loadstone_core::engine::{self, EngineUi, InstallPlan, RetryChoice};
use loadstone_core::release::sha256_bytes;
use loadstone_core::track::{InstalledState, StateStore};
use loadstone_core::types::{GameManifest, ProjectManifest};

/// An EngineUi that answers nothing and can run a hook when the engine
/// announces its roll back.
#[derive(Default)]
struct Ui {
    on_roll_back: Option<Box<dyn FnMut()>>,
    log: Vec<String>,
}

impl EngineUi for Ui {
    fn log(&mut self, message: &str) {
        if message == loadstone_core::t!("engine-install-failed-rolling-back") {
            if let Some(hook) = &mut self.on_roll_back {
                hook();
            }
        }
        self.log.push(message.to_string());
    }
    fn progress(&mut self, _percent: u32) {}
    fn confirm(&mut self, _message: &str) -> bool {
        false
    }
    fn retry_skip_cancel(&mut self, _message: &str) -> RetryChoice {
        RetryChoice::Cancel
    }
    fn pick_directory(&mut self, _id: &str, _prompt: &str, _suggest: Option<&str>) -> Option<PathBuf> {
        None
    }
}

fn make_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut buf = Vec::new();
    {
        let mut writer = zip::ZipWriter::new(Cursor::new(&mut buf));
        for (name, data) in entries {
            writer.start_file(name.to_string(), zip::write::SimpleFileOptions::default()).unwrap();
            writer.write_all(data).unwrap();
        }
        writer.finish().unwrap();
    }
    buf
}

fn game() -> GameManifest {
    serde_json::from_value(serde_json::json!({
        "manifestVersion": 1, "kind": "game", "id": "testgame", "name": "Test Game",
        "detect": { "markers": ["Game.exe"] },
        "userData": { loadstone_core::context::current_platform(): "unused" },
        "paths": { "mods": "${gameDir}/Mods" }
    }))
    .unwrap()
}

/// The mod: its archive goes to Mods/Blindfold, and `Plugins/**` to the
/// game folder's Plugins (which the test game ships as a file, so an
/// archive carrying Plugins/ fails partway through extraction).
fn blindfold(more_install: serde_json::Value, more_fields: serde_json::Value) -> ProjectManifest {
    let mut install = vec![serde_json::json!({ "step": "extract-archive", "routes": [
        { "from": "Blindfold/**", "to": "${game.mods}/Blindfold" },
        { "from": "Plugins/**", "to": "${gameDir}/Plugins" }
    ] })];
    if let serde_json::Value::Array(more) = more_install {
        install.extend(more);
    }
    let mut manifest = serde_json::json!({
        "manifestVersion": 1, "id": "blindfold", "name": "Blindfold", "game": "testgame",
        "install": install
    });
    if let serde_json::Value::Object(fields) = more_fields {
        manifest.as_object_mut().unwrap().extend(fields);
    }
    serde_json::from_value(manifest).unwrap()
}

fn failing_expect() -> serde_json::Value {
    serde_json::json!([
        { "step": "expect", "checks": [ { "fileExists": "${game.mods}/Blindfold/never.txt", "message": "payload missing" } ] }
    ])
}

struct Fixture {
    tmp: tempfile::TempDir,
    game_dir: PathBuf,
    user_data: PathBuf,
    store: StateStore,
}

impl Fixture {
    fn mods(&self) -> PathBuf {
        self.game_dir.join("Mods")
    }
}

fn write(path: &Path, contents: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

fn set_readonly(path: &Path) {
    let mut perms = std::fs::metadata(path).unwrap().permissions();
    perms.set_readonly(true);
    std::fs::set_permissions(path, perms).unwrap();
}

/// A game folder with another mod in it and nothing of Blindfold's.
fn fresh() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let game_dir = tmp.path().join("Test Game");
    write(&game_dir.join("Game.exe"), b"exe");
    write(&game_dir.join("Plugins"), b"the game's own file named Plugins");
    write(&game_dir.join("Mods/OtherMod/keep.lua"), b"another mod");
    let user_data = tmp.path().join("docs");
    std::fs::create_dir_all(&user_data).unwrap();
    let store = StateStore::open(Some(tmp.path().join("state"))).unwrap();
    Fixture { game_dir, user_data, store, tmp }
}

/// The same, plus an older Blindfold placed without Loadstone.
fn unrecorded_copy() -> Fixture {
    let fx = fresh();
    let b = fx.mods().join("Blindfold");
    write(&b.join("main.lua"), b"old main");
    write(&b.join("lovely.toml"), b"old toml");
    write(&b.join("old_only.lua"), b"only in the old copy");
    write(&b.join("config.ini"), b"old config");
    set_readonly(&b.join("config.ini"));
    fx
}

fn install(fx: &Fixture, manifest: &ProjectManifest, version: &str, zip: &[u8], ui: &mut Ui) -> Result<InstalledState> {
    let mut ctx = InstallContext::build(&game(), fx.game_dir.clone(), Some(fx.user_data.clone()), "steam".into())?;
    let sha = sha256_bytes(zip);
    engine::install(
        &fx.store,
        &mut ctx,
        &InstallPlan {
            manifest,
            game_id: "testgame".into(),
            version: version.into(),
            channel: "stable".into(),
            install_steps: &manifest.install,
            uninstall_steps: &manifest.uninstall,
            user_data_decl: &[],
            cleanup_legacy: &manifest.cleanup_legacy,
            artifact: zip,
            artifact_id: None,
            expected_sha256: Some(&sha),
            extra_artifacts: &[],
            preserve: &manifest.preserve,
            keep_existing: false,
            dependent_of: None,
            settings: manifest.settings.as_ref(),
            actions: &[],
            launch: &[],
            strip_top_level: false,
        },
        ui,
    )
}

#[derive(Debug, PartialEq, Eq)]
enum Node {
    Dir,
    File { bytes: Vec<u8>, readonly: bool },
}

/// Every folder and file under the fixture's temporary root: the game
/// folder, user data, the state store, and any install journal.
fn snapshot(fx: &Fixture) -> BTreeMap<PathBuf, Node> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Node>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let rel = path.strip_prefix(root).unwrap().to_path_buf();
            let meta = std::fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                out.insert(rel, Node::Dir);
                walk(root, &path, out);
            } else {
                let bytes = std::fs::read(&path).unwrap();
                out.insert(rel, Node::File { bytes, readonly: meta.permissions().readonly() });
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(fx.tmp.path(), fx.tmp.path(), &mut out);
    out
}

fn assert_unchanged(before: &BTreeMap<PathBuf, Node>, fx: &Fixture) {
    let after = snapshot(fx);
    for (path, node) in before {
        match after.get(path) {
            None => panic!("{} is gone", path.display()),
            Some(n) if n != node => panic!("{} changed: was {node:?}, now {n:?}", path.display()),
            _ => {}
        }
    }
    for path in after.keys() {
        assert!(before.contains_key(path), "{} was left behind", path.display());
    }
}

/// A payload that extracts whole: new files, a new folder, and files the
/// old copy also has (one of them read-only there).
fn v2_zip() -> Vec<u8> {
    make_zip(&[
        ("Blindfold/main.lua", b"v2 main"),
        ("Blindfold/lovely.toml", b"v2 toml"),
        ("Blindfold/config.ini", b"v2 config"),
        ("Blindfold/readme.txt", b"v2 readme"),
        ("Blindfold/new/added.lua", b"v2 added"),
    ])
}

/// The same payload, failing partway: the last entry can't be written,
/// after the others were.
fn v2_zip_failing_midway() -> Vec<u8> {
    make_zip(&[
        ("Blindfold/main.lua", b"v2 main"),
        ("Blindfold/lovely.toml", b"v2 toml"),
        ("Blindfold/config.ini", b"v2 config"),
        ("Blindfold/new/added.lua", b"v2 added"),
        ("Plugins/hook.dll", b"blocked by the file named Plugins"),
    ])
}

fn fails_unchanged(fx: &Fixture, manifest: &ProjectManifest, zip: &[u8], expect_in_error: &str) {
    let before = snapshot(fx);
    let err = install(fx, manifest, "2.0.0", zip, &mut Ui::default()).unwrap_err();
    assert!(format!("{err:#}").contains(expect_in_error), "{err:#}");
    assert_unchanged(&before, fx);
}

fn v1(fx: &Fixture) -> InstalledState {
    let manifest = blindfold(serde_json::json!([]), serde_json::json!({}));
    let zip = make_zip(&[
        ("Blindfold/main.lua", b"v1 main"),
        ("Blindfold/lovely.toml", b"v1 toml"),
        ("Blindfold/v1_only.lua", b"only in v1"),
    ]);
    install(fx, &manifest, "1.0.0", &zip, &mut Ui::default()).unwrap()
}

#[test]
fn a_fresh_install_failing_its_expect_check_changes_nothing() {
    let fx = fresh();
    fails_unchanged(&fx, &blindfold(failing_expect(), serde_json::json!({})), &v2_zip(), "payload missing");
}

#[test]
fn a_fresh_install_failing_during_extraction_changes_nothing() {
    let fx = fresh();
    fails_unchanged(&fx, &blindfold(serde_json::json!([]), serde_json::json!({})), &v2_zip_failing_midway(), "Plugins");
}

#[test]
fn an_install_over_an_unrecorded_copy_failing_its_expect_check_keeps_that_copy() {
    let fx = unrecorded_copy();
    fails_unchanged(&fx, &blindfold(failing_expect(), serde_json::json!({})), &v2_zip(), "payload missing");
}

#[test]
fn an_install_over_an_unrecorded_copy_failing_during_extraction_keeps_that_copy() {
    let fx = unrecorded_copy();
    fails_unchanged(&fx, &blindfold(serde_json::json!([]), serde_json::json!({})), &v2_zip_failing_midway(), "Plugins");
}

#[test]
fn an_update_failing_its_expect_check_keeps_the_previous_version() {
    let fx = fresh();
    let prior = v1(&fx);
    fails_unchanged(&fx, &blindfold(failing_expect(), serde_json::json!({})), &v2_zip(), "payload missing");
    let record = fx.store.load("testgame", "blindfold", &fx.game_dir).unwrap().unwrap();
    assert_eq!(record.version, "1.0.0");
    assert_eq!(record.files, prior.files);
    // The previous version is still whole and still uninstalls cleanly.
    engine::uninstall(&fx.store, &record, Some(false), &mut Ui::default()).unwrap();
    assert!(!fx.mods().join("Blindfold").exists());
}

#[test]
fn an_update_failing_during_extraction_keeps_the_previous_version() {
    let fx = fresh();
    v1(&fx);
    fails_unchanged(&fx, &blindfold(serde_json::json!([]), serde_json::json!({})), &v2_zip_failing_midway(), "Plugins");
    assert_eq!(fx.store.load("testgame", "blindfold", &fx.game_dir).unwrap().unwrap().version, "1.0.0");
}

#[test]
fn files_removed_by_delete_files_come_back() {
    let fx = unrecorded_copy();
    write(&fx.game_dir.join("Tolk.dll"), b"a screen reader bridge");
    set_readonly(&fx.game_dir.join("Tolk.dll"));
    write(&fx.mods().join("Loader/core.dll"), b"loader");
    std::fs::create_dir_all(fx.mods().join("Empty")).unwrap();
    let mut steps = vec![serde_json::json!({ "step": "delete-files", "paths": [
        "${gameDir}/Tolk.dll", "${game.mods}/Loader/core.dll", "${game.mods}/Empty", "${gameDir}/missing.dll",
        "${game.mods}/Blindfold/old_only.lua"
    ] })];
    steps.extend(failing_expect().as_array().unwrap().iter().cloned());
    let manifest = blindfold(serde_json::Value::Array(steps), serde_json::json!({}));
    fails_unchanged(&fx, &manifest, &v2_zip(), "payload missing");
}

#[test]
fn paths_removed_by_cleanup_legacy_come_back() {
    let fx = unrecorded_copy();
    write(&fx.game_dir.join("nvdaControllerClient64.dll"), b"nvda");
    write(&fx.mods().join("BlindfoldLegacy/init.lua"), b"legacy init");
    write(&fx.mods().join("BlindfoldLegacy/lib/deep/x.lua"), b"legacy deep");
    std::fs::create_dir_all(fx.mods().join("BlindfoldLegacy/empty")).unwrap();
    let manifest = blindfold(
        failing_expect(),
        serde_json::json!({ "cleanupLegacy": [
            "${gameDir}/nvdaControllerClient64.dll", "${game.mods}/BlindfoldLegacy"
        ] }),
    );
    fails_unchanged(&fx, &manifest, &v2_zip(), "payload missing");
}

#[test]
fn edits_copies_folders_and_settings_are_undone_when_saving_the_record_fails() {
    let fx = unrecorded_copy();
    // A JSON file with a byte-order mark, which edit-json writes back
    // without one, and an INI file.
    let json = fx.user_data.join("modlist.json");
    write(&json, b"\xef\xbb\xbf{\"enabled\": [\"OtherMod\"], \"x\": 1}");
    let ini = fx.game_dir.join("config.ini");
    write(&ini, b"; settings\r\n[Mods]\r\nEnabled = 0\r\n");
    write(&fx.game_dir.join("Docs/readme.txt"), b"game readme");
    let manifest = blindfold(
        serde_json::json!([
            { "step": "edit-json", "file": "${userData}/modlist.json",
              "ops": [ { "op": "append-unique", "path": "enabled", "value": "Blindfold" } ] },
            { "step": "edit-json", "file": "${userData}/new/created.json", "createIfMissing": true,
              "ops": [ { "op": "set", "path": "a", "value": 1 } ] },
            { "step": "edit-ini", "file": "${gameDir}/config.ini",
              "ops": [ { "op": "set", "section": "Mods", "key": "Enabled", "value": 1 } ] },
            { "step": "ensure-dirs", "paths": ["${game.mods}/Blindfold/Cache/Deep"] },
            { "step": "copy-files", "from": "${game.mods}/Blindfold/main.lua", "to": "${gameDir}/Docs/readme.txt" }
        ]),
        serde_json::json!({
            "settings": {
                "storage": { "file": "${userData}/blindfold/settings.json" },
                "entries": [ { "id": "speech", "type": "boolean", "default": true, "label": "Speech" } ]
            },
            // Resolving the uninstall steps fails, after every step and the
            // settings file, just before the record is saved.
            "uninstall": [ { "step": "delete-files", "paths": ["${noSuchToken}/x.txt"] } ]
        }),
    );
    fails_unchanged(&fx, &manifest, &v2_zip(), "noSuchToken");
}

#[test]
fn preserved_originals_and_an_adopted_one_stay_as_they_were() {
    let fx = fresh();
    // An earlier installer renamed the stock DLL and left its proxy.
    write(&fx.game_dir.join("lua51_original.dll"), b"stock lua");
    write(&fx.game_dir.join("lua51.dll"), b"old installer proxy");
    write(&fx.game_dir.join("core.dll"), b"stock core");
    let mut manifest = blindfold(
        failing_expect(),
        serde_json::json!({ "preserve": [
            { "path": "${gameDir}/lua51.dll", "as": "${gameDir}/lua51_original.dll" },
            "${gameDir}/core.dll"
        ] }),
    );
    manifest.install[0] = serde_json::from_value(serde_json::json!({ "step": "extract-archive", "routes": [
        { "from": "Blindfold/**", "to": "${game.mods}/Blindfold" },
        { "from": "lua51.dll", "to": "${gameDir}/lua51.dll" },
        { "from": "core.dll", "to": "${gameDir}/core.dll" }
    ] }))
    .unwrap();
    let zip = make_zip(&[
        ("Blindfold/main.lua", b"v2 main"),
        ("lua51.dll", b"new proxy"),
        ("core.dll", b"forked core"),
    ]);
    fails_unchanged(&fx, &manifest, &zip, "payload missing");
}

#[test]
fn an_update_of_a_mod_with_preserved_originals_keeps_them_when_it_fails() {
    let fx = fresh();
    write(&fx.game_dir.join("core.dll"), b"stock core");
    let routes = serde_json::json!({ "step": "extract-archive", "routes": [
        { "from": "Blindfold/**", "to": "${game.mods}/Blindfold" },
        { "from": "core.dll", "to": "${gameDir}/core.dll" }
    ] });
    let fields = serde_json::json!({ "preserve": ["${gameDir}/core.dll"] });
    let mut good = blindfold(serde_json::json!([]), fields.clone());
    good.install[0] = serde_json::from_value(routes.clone()).unwrap();
    let zip = make_zip(&[("Blindfold/main.lua", b"v1"), ("core.dll", b"fork v1")]);
    install(&fx, &good, "1.0.0", &zip, &mut Ui::default()).unwrap();

    let mut bad = blindfold(failing_expect(), fields);
    bad.install[0] = serde_json::from_value(routes).unwrap();
    let zip = make_zip(&[("Blindfold/main.lua", b"v2"), ("core.dll", b"fork v2")]);
    fails_unchanged(&fx, &bad, &zip, "payload missing");

    // The kept original still comes back on uninstall.
    let record = fx.store.load("testgame", "blindfold", &fx.game_dir).unwrap().unwrap();
    engine::uninstall(&fx.store, &record, Some(false), &mut Ui::default()).unwrap();
    assert_eq!(std::fs::read(fx.game_dir.join("core.dll")).unwrap(), b"stock core");
}

/// Whether permissions stop this process (they don't for root).
#[cfg(unix)]
fn permissions_apply(dir: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    let probe = dir.join("probe");
    std::fs::create_dir_all(&probe).unwrap();
    std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o555)).unwrap();
    let blocked = std::fs::write(probe.join("x"), b"x").is_err();
    std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::remove_dir_all(&probe).unwrap();
    blocked
}

#[cfg(unix)]
#[test]
fn a_roll_back_that_is_blocked_is_finished_by_the_next_attempt() {
    use std::os::unix::fs::PermissionsExt as _;

    let fx = unrecorded_copy();
    if !permissions_apply(fx.tmp.path()) {
        return; // running as root
    }
    let before = snapshot(&fx);
    let manifest = blindfold(failing_expect(), serde_json::json!({}));

    // The folder locks the moment the roll back starts, the way a running
    // game holds files: the new file and folder in it can't be removed.
    let blindfold_dir = fx.mods().join("Blindfold");
    let locked = blindfold_dir.clone();
    let mut ui = Ui {
        on_roll_back: Some(Box::new(move || {
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        })),
        ..Default::default()
    };
    let err = install(&fx, &manifest, "2.0.0", &v2_zip(), &mut ui).unwrap_err();
    std::fs::set_permissions(&blindfold_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let text = format!("{err:#}");
    assert!(text.contains("payload missing"), "{text}");
    assert!(text.contains(&loadstone_core::t!("engine-rollback-incomplete")), "{text}");
    let journal = fx.store.journal_dir("testgame", "blindfold", &fx.game_dir);
    assert!(loadstone_core::journal::Journal::is_pending(&journal), "what is left stays in the journal");

    // The next attempt puts the rest back before it starts, then fails
    // and rolls back on its own: everything is as it was.
    let mut ui = Ui::default();
    let err = install(&fx, &manifest, "2.0.0", &v2_zip(), &mut ui).unwrap_err();
    assert!(format!("{err:#}").contains("payload missing"));
    assert!(ui.log.contains(&loadstone_core::t!("engine-unfinished-install")), "{:?}", ui.log);
    assert_unchanged(&before, &fx);
}

#[cfg(unix)]
#[test]
fn an_uninstall_finishes_a_blocked_roll_back_of_an_update_first() {
    use std::os::unix::fs::PermissionsExt as _;

    let fx = fresh();
    if !permissions_apply(fx.tmp.path()) {
        return; // running as root
    }
    let prior = v1(&fx);
    let blindfold_dir = fx.mods().join("Blindfold");
    let locked = blindfold_dir.clone();
    let mut ui = Ui {
        on_roll_back: Some(Box::new(move || {
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        })),
        ..Default::default()
    };
    let manifest = blindfold(failing_expect(), serde_json::json!({}));
    assert!(install(&fx, &manifest, "2.0.0", &v2_zip(), &mut ui).is_err());
    std::fs::set_permissions(&blindfold_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

    // Uninstalling the previous version finishes the roll back first, so
    // neither version's files are left.
    engine::uninstall(&fx.store, &prior, Some(false), &mut Ui::default()).unwrap();
    assert!(!blindfold_dir.exists(), "{:?}", std::fs::read_dir(&blindfold_dir).map(|d| d.count()));
    assert!(fx.store.load("testgame", "blindfold", &fx.game_dir).unwrap().is_none());
    assert!(!fx.store.journal_base().exists());
}

#[test]
fn a_successful_install_over_an_unrecorded_copy_leaves_no_journal() {
    let fx = unrecorded_copy();
    let manifest = blindfold(serde_json::json!([]), serde_json::json!({}));
    let state = install(&fx, &manifest, "2.0.0", &v2_zip(), &mut Ui::default()).unwrap();
    assert_eq!(std::fs::read(fx.mods().join("Blindfold/main.lua")).unwrap(), b"v2 main");
    assert!(!fx.store.journal_base().exists());
    assert_eq!(state.files.len(), 5);
}
