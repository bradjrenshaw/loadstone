//! The `edit-xml` step (SPEC 9.14) run by the engine, and its validation.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use loadstone_core::context::{current_platform, InstallContext};
use loadstone_core::engine::{self, Artifacts, EngineUi, RetryChoice};
use loadstone_core::types::{Detect, GameManifest, Step};
use loadstone_core::validate::{validate_value, Severity, ValidationContext};

#[derive(Default)]
struct Ui {
    log: Vec<String>,
}

impl EngineUi for Ui {
    fn log(&mut self, message: &str) {
        self.log.push(message.to_string());
    }
    fn progress(&mut self, _percent: u32) {}
    fn confirm(&mut self, _message: &str) -> bool {
        true
    }
    fn retry_skip_cancel(&mut self, _message: &str) -> RetryChoice {
        RetryChoice::Cancel
    }
    fn pick_directory(
        &mut self,
        _id: &str,
        _prompt: &str,
        _suggest: Option<&str>,
    ) -> Option<PathBuf> {
        None
    }
    fn choose(
        &mut self,
        _id: &str,
        _prompt: &str,
        _choices: &[String],
        default: usize,
    ) -> Option<usize> {
        Some(default)
    }
    fn copy_to_clipboard(&mut self, _text: &str) -> bool {
        false
    }
}

fn ctx(tmp: &Path) -> InstallContext {
    std::fs::create_dir_all(tmp.join("game")).unwrap();
    let game = GameManifest {
        manifest_version: Some(1),
        kind: Some(loadstone_core::types::Kind::Game),
        id: "g".into(),
        name: "G".into(),
        detect: serde_json::from_value::<Detect>(serde_json::json!({})).unwrap(),
        user_data: BTreeMap::from([(current_platform().to_string(), "unused".into())]),
        paths: BTreeMap::new(),
    };
    InstallContext::build(
        &game,
        tmp.join("game"),
        Some(tmp.join("ud")),
        "steam".into(),
    )
    .unwrap()
}

fn run(ctx: &mut InstallContext, ui: &mut Ui, steps: serde_json::Value) -> anyhow::Result<()> {
    let steps: Vec<Step> = serde_json::from_value(steps).unwrap();
    engine::run_steps(
        ctx,
        &steps,
        &Artifacts::default(),
        false,
        &mut Vec::new(),
        ui,
    )
}

fn descriptor(content: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\" standalone=\"no\"?>\n\
<application xmlns=\"http://ns.adobe.com/air/application/32.0\">\n\
\t<id>TheBannerSaga2</id>\n\
\t<initialWindow>\n\
\t\t<content>{content}</content>\n\
\t</initialWindow>\n\
</application>\n"
    )
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn boot_step() -> serde_json::Value {
    serde_json::json!([
        { "step": "edit-xml",
          "file": "${gameDir}/The Banner Saga*.app/Contents/Resources/META-INF/AIR/application.xml",
          "ops": [ { "op": "set", "path": "application/initialWindow/content", "value": "bsa/boot.swf" } ] }
    ])
}

#[test]
fn a_glob_edits_the_game_descriptor_and_not_the_editors() {
    let tmp = tempfile::tempdir().unwrap();
    let game = tmp.path().join("game");
    let ours = game.join("The Banner Saga 2.app/Contents/Resources/META-INF/AIR/application.xml");
    let editor = game.join("ZenoSaga2.app/Contents/Resources/META-INF/AIR/application.xml");
    write(&ours, &descriptor("app.game-saga2.air.swf"));
    write(&editor, &descriptor("app.editor.swf"));
    let mut ctx = ctx(tmp.path());

    let mut ui = Ui::default();
    run(&mut ctx, &mut ui, boot_step()).unwrap();
    assert_eq!(
        std::fs::read_to_string(&ours).unwrap(),
        descriptor("bsa/boot.swf")
    );
    assert_eq!(
        std::fs::read_to_string(&editor).unwrap(),
        descriptor("app.editor.swf")
    );
    assert_eq!(ui.log.len(), 1, "{:?}", ui.log);

    // Running it again finds the file already right and says nothing.
    let mut ui = Ui::default();
    run(&mut ctx, &mut ui, boot_step()).unwrap();
    assert!(ui.log.is_empty(), "{:?}", ui.log);
    assert_eq!(
        std::fs::read_to_string(&ours).unwrap(),
        descriptor("bsa/boot.swf")
    );
}

#[test]
fn a_missing_file_or_element_fails_the_step() {
    let tmp = tempfile::tempdir().unwrap();
    let mut ctx = ctx(tmp.path());
    let err = run(&mut ctx, &mut Ui::default(), boot_step()).unwrap_err();
    assert!(
        format!("{err:#}").contains("edit-xml: no file matches"),
        "{err:#}"
    );

    let file = tmp
        .path()
        .join("game/The Banner Saga.app/Contents/Resources/META-INF/AIR/application.xml");
    let without = descriptor("x").replace("\t\t<content>x</content>\n", "");
    write(&file, &without);
    let err = run(&mut ctx, &mut Ui::default(), boot_step()).unwrap_err();
    assert!(
        format!("{err:#}").contains("no element matches application/initialWindow/content"),
        "{err:#}"
    );
    assert_eq!(std::fs::read_to_string(&file).unwrap(), without);
}

#[test]
fn a_file_outside_the_allowed_roots_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let outside = tmp.path().join("elsewhere/settings.xml");
    write(&outside, "<r><v>1</v></r>");
    let mut ctx = ctx(tmp.path());
    let err = run(
        &mut ctx,
        &mut Ui::default(),
        serde_json::json!([
            { "step": "edit-xml", "file": outside.to_string_lossy(),
              "ops": [ { "op": "set", "path": "r/v", "value": 2 } ] }
        ]),
    )
    .unwrap_err();
    assert!(
        format!("{err:#}").contains("refusing to write outside allowed roots"),
        "{err:#}"
    );
    assert_eq!(
        std::fs::read_to_string(&outside).unwrap(),
        "<r><v>1</v></r>"
    );
}

fn diagnostics(doc: serde_json::Value, severity: Severity) -> String {
    validate_value(&doc, &ValidationContext::default())
        .diagnostics
        .iter()
        .filter(|d| d.severity == severity)
        .map(|d| format!("{}: {}", d.location, d.message))
        .collect::<Vec<_>>()
        .join("\n")
}

fn tool(version: u32, install: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "manifestVersion": version, "kind": "tool", "id": "t", "name": "T", "description": "d",
        "authors": ["a"], "install": install
    })
}

#[test]
fn the_validator_accepts_the_step() {
    let found = diagnostics(tool(4, boot_step()), Severity::Error);
    assert_eq!(found, "", "{found}");
    let found = diagnostics(
        tool(
            4,
            serde_json::json!([
                { "step": "edit-xml", "file": "${userData}/ModsConfig.xml", "ops": [
                    { "op": "append-unique", "path": "ModsConfigData/activeMods/li", "value": "x" },
                    { "op": "remove", "path": "ModsConfigData/activeMods/li[.=y]" },
                    { "op": "set", "path": "ModsConfigData/mod[@id=x]", "attribute": "on", "value": true }
                ] }
            ]),
        ),
        Severity::Error,
    );
    assert_eq!(found, "", "{found}");
}

#[test]
fn the_step_needs_manifest_version_4() {
    let found = diagnostics(tool(3, boot_step()), Severity::Error);
    assert!(
        found.contains(
            "manifestVersion: the edit-xml step at install/0 needs \"manifestVersion\": 4"
        ),
        "{found}"
    );
    // One message, for the highest version needed.
    let mut both = boot_step();
    both.as_array_mut()
        .unwrap()
        .push(serde_json::json!({ "step": "ask", "id": "q", "prompt": "Q?" }));
    let found = diagnostics(tool(1, both), Severity::Error);
    assert_eq!(found.matches("manifestVersion").count(), 2, "{found}"); // location and message
    assert!(found.contains("needs \"manifestVersion\": 4"), "{found}");
}

#[test]
fn the_validator_checks_ops() {
    let doc = tool(
        4,
        serde_json::json!([
            { "step": "edit-xml", "file": "${gameDir}/a.xml", "ops": [] },
            { "step": "edit-xml", "file": "${gameDir}/a.xml", "ops": [
                { "op": "set", "path": "a//b", "value": 1 },
                { "op": "set", "path": "a/b" },
                { "op": "set", "path": "a/b", "value": [1] },
                { "op": "append-unique", "path": "a", "value": "x" },
                { "op": "append-unique", "path": "a/b[.=x]", "value": "x" },
                { "op": "append-unique", "path": "a/b", "value": "x", "attribute": "id" },
                { "op": "remove", "path": "a" },
                { "op": "set", "path": "a/b", "attribute": "xmlns:q", "value": "u" },
                { "op": "set", "path": "a/b", "attribute": "q:id", "value": "u" },
                { "op": "remove", "path": "a/b", "value": 1, "optional": true }
            ] }
        ]),
    );
    let errors = diagnostics(doc.clone(), Severity::Error);
    for expected in [
        "install/0/ops: must not be empty",
        "install/1/ops/0/path: has an empty element name",
        "install/1/ops/1: op \"set\" requires a \"value\"",
        "install/1/ops/2/value: XML values must be a string, number, or boolean",
        "install/1/ops/3/path: append-unique needs the parent's path",
        "install/1/ops/4/path: the element append-unique adds can't have selectors",
        "install/1/ops/5/attribute: append-unique adds an element",
        "install/1/ops/6/path: the root element can't be removed",
        "install/1/ops/7/attribute: namespace declarations can't be edited",
        "install/1/ops/8/attribute: must be an attribute name without a namespace prefix",
    ] {
        assert!(
            errors.contains(expected),
            "missing {expected:?} in\n{errors}"
        );
    }
    let warnings = diagnostics(doc, Severity::Warning);
    assert!(
        warnings.contains("install/1/ops/9/value: remove takes no value"),
        "{warnings}"
    );
    assert!(
        warnings.contains("install/1/ops/9/optional: remove never fails"),
        "{warnings}"
    );
}
