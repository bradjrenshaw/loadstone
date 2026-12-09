//! The `ask` step and the `var` condition (SPEC 9): a question in a step
//! list, and later steps that depend on the answer.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use loadstone_core::context::{current_platform, InstallContext};
use loadstone_core::engine::{self, Artifacts, EngineUi, RetryChoice};
use loadstone_core::types::{Detect, GameManifest, Step};
use loadstone_core::validate::{validate_value, Severity, ValidationContext};

/// Answers yes/no questions with `yes`, picks choice `pick` (None cancels),
/// and records what it was asked and told.
struct Ui {
    yes: bool,
    pick: Option<usize>,
    asked: Vec<String>,
    log: Vec<String>,
    clipboard: Option<String>,
}

impl Ui {
    fn new(yes: bool) -> Self {
        Ui { yes, pick: Some(0), asked: Vec::new(), log: Vec::new(), clipboard: None }
    }
}

impl EngineUi for Ui {
    fn log(&mut self, message: &str) {
        self.log.push(message.to_string());
    }
    fn progress(&mut self, _percent: u32) {}
    fn confirm(&mut self, message: &str) -> bool {
        self.asked.push(message.to_string());
        self.yes
    }
    fn retry_skip_cancel(&mut self, _message: &str) -> RetryChoice {
        RetryChoice::Cancel
    }
    fn pick_directory(&mut self, _id: &str, _prompt: &str, _suggest: Option<&str>) -> Option<PathBuf> {
        None
    }
    fn choose(&mut self, _id: &str, prompt: &str, choices: &[String], default: usize) -> Option<usize> {
        self.asked.push(format!("{prompt} [{}] default {default}", choices.join("|")));
        self.pick
    }
    fn copy_to_clipboard(&mut self, text: &str) -> bool {
        self.clipboard = Some(text.to_string());
        true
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
    InstallContext::build(&game, tmp.join("game"), Some(tmp.join("ud")), "steam".into()).unwrap()
}

fn run(ctx: &mut InstallContext, ui: &mut Ui, steps: serde_json::Value) -> anyhow::Result<()> {
    let steps: Vec<Step> = serde_json::from_value(steps).unwrap();
    engine::run_steps(ctx, &steps, &Artifacts::default(), false, &mut Vec::new(), ui)
}

fn copy_offer() -> serde_json::Value {
    serde_json::json!([
        { "step": "ask", "id": "copy", "prompt": "Copy the line for ${gameDir}?" },
        { "step": "notice", "when": { "var": { "copy": "yes" } },
          "message": "Paste it.", "clipboard": "the line" },
        { "step": "notice", "when": { "var": { "copy": "no" } }, "message": "Not copied." }
    ])
}

#[test]
fn a_yes_runs_the_steps_that_wait_for_yes() {
    let tmp = tempfile::tempdir().unwrap();
    let mut ctx = ctx(tmp.path());
    let mut ui = Ui::new(true);
    run(&mut ctx, &mut ui, copy_offer()).unwrap();
    // The prompt's tokens are filled in before it is asked.
    assert_eq!(ui.asked, vec![format!("Copy the line for {}?", tmp.path().join("game").display())]);
    assert_eq!(ui.clipboard.as_deref(), Some("the line"));
    assert!(ui.log.iter().any(|l| l == "Paste it."));
    assert!(!ui.log.iter().any(|l| l == "Not copied."));
}

#[test]
fn a_no_runs_the_steps_that_wait_for_no() {
    let tmp = tempfile::tempdir().unwrap();
    let mut ctx = ctx(tmp.path());
    let mut ui = Ui::new(false);
    run(&mut ctx, &mut ui, copy_offer()).unwrap();
    assert_eq!(ui.clipboard, None);
    assert_eq!(ui.log, vec!["Not copied.".to_string()]);
}

#[test]
fn a_question_that_was_skipped_answers_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let mut ctx = ctx(tmp.path());
    let mut ui = Ui::new(true);
    run(
        &mut ctx,
        &mut ui,
        serde_json::json!([
            { "step": "ask", "id": "copy", "prompt": "Copy?", "when": { "platform": "no-such-platform" } },
            { "step": "notice", "when": { "var": { "copy": "yes" } }, "message": "yes" },
            { "step": "notice", "when": { "var": { "copy": "no" } }, "message": "no" },
            { "step": "notice", "when": { "not": { "var": { "copy": ["yes", "no"] } } }, "message": "not asked" }
        ]),
    )
    .unwrap();
    assert!(ui.asked.is_empty());
    assert_eq!(ui.log, vec!["not asked".to_string()]);
}

#[test]
fn choices_bind_the_chosen_value_and_cancelling_stops_the_list() {
    let steps = serde_json::json!([
        { "step": "ask", "id": "reader", "prompt": "Which screen reader?", "default": "jaws",
          "choices": [ { "value": "nvda", "label": "NVDA" }, { "value": "jaws", "label": "JAWS" } ] },
        { "step": "notice", "message": "Chose ${var.reader}." },
        { "step": "notice", "when": { "var": { "reader": ["jaws", "other"] } }, "message": "JAWS extras." }
    ]);
    let tmp = tempfile::tempdir().unwrap();
    let mut ctx = ctx(tmp.path());

    let mut ui = Ui::new(true);
    ui.pick = Some(1);
    run(&mut ctx, &mut ui, steps.clone()).unwrap();
    assert_eq!(ui.asked, vec!["Which screen reader? [NVDA|JAWS] default 1".to_string()]);
    assert_eq!(ui.log, vec!["Chose jaws.".to_string(), "JAWS extras.".to_string()]);

    let mut ui = Ui::new(true);
    ui.pick = Some(0);
    run(&mut ctx, &mut ui, steps.clone()).unwrap();
    assert_eq!(ui.log, vec!["Chose nvda.".to_string()]);

    let mut ui = Ui::new(true);
    ui.pick = None;
    assert!(run(&mut ctx, &mut ui, steps).is_err());
    assert!(ui.log.is_empty());
}

fn errors(doc: serde_json::Value) -> String {
    validate_value(&doc, &ValidationContext::default())
        .diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Error)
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
fn the_validator_accepts_a_question_and_its_uses() {
    let found = errors(tool(3, copy_offer()));
    assert_eq!(found, "", "{found}");
}

#[test]
fn the_validator_checks_questions_and_var_conditions() {
    let found = errors(tool(
        3,
        serde_json::json!([
            { "step": "notice", "message": "early", "when": { "var": { "copy": "yes" } } },
            { "step": "ask", "id": "copy", "prompt": "Copy?" },
            { "step": "ask", "id": "copy", "prompt": "Again?" },
            { "step": "notice", "message": "m", "when": { "var": { "copy": "maybe" } } },
            { "step": "ask", "id": "reader", "prompt": "Which?", "default": "sapi",
              "choices": [ { "value": "nvda", "label": "NVDA" }, { "value": "nvda", "label": "" } ] },
            { "step": "notice", "message": "m", "when": { "not": { "var": { "reader": "jaws" } } } }
        ]),
    ));
    assert!(found.contains("install/0/when/var/copy: \"copy\" is not bound here"), "{found}");
    assert!(found.contains("install/2/id: \"copy\" is already bound"), "{found}");
    assert!(found.contains("\"maybe\" is not an answer of \"copy\" (it answers yes, no)"), "{found}");
    assert!(found.contains("duplicate choice \"nvda\""), "{found}");
    assert!(found.contains("install/4/choices/1/label: must not be empty"), "{found}");
    assert!(found.contains("\"sapi\" is not one of the choices"), "{found}");
    assert!(found.contains("install/5/when/not/var/reader: \"jaws\" is not an answer of \"reader\""), "{found}");
}

#[test]
fn questions_and_var_conditions_need_manifest_version_3() {
    let found = errors(tool(2, copy_offer()));
    assert!(found.contains("manifestVersion: the ask step at install/0 needs \"manifestVersion\": 3"), "{found}");
    // A var condition on a pick-directory variable alone needs it too.
    let found = errors(tool(
        1,
        serde_json::json!([
            { "step": "pick-directory", "id": "dir", "prompt": "Where?" },
            { "step": "notice", "message": "m", "when": { "var": { "dir": "/x" } } }
        ]),
    ));
    assert!(found.contains("the var condition at install/1/when needs \"manifestVersion\": 3"), "{found}");
}
