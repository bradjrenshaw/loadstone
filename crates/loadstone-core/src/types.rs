//! Serde types for the package formats defined in SPEC.md (manifestVersion 4).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use crate::i18n::LocalizedText;

/// The newest manifest version this build understands. Version 2 added
/// translated text (SPEC 18); version 3 the `ask` step and the `var`
/// condition (SPEC 9); version 4 the `edit-xml` step (SPEC 9.14).
/// Everything else reads the same in all four.
pub const MANIFEST_VERSION: u32 = 4;

/// Refuse a package file written for a newer Loadstone (SPEC 17), before
/// parsing it: its fields may not mean what this build thinks.
pub fn check_manifest_version(doc: &Value) -> anyhow::Result<()> {
    match doc.get("manifestVersion").and_then(Value::as_u64) {
        Some(v) if v > u64::from(MANIFEST_VERSION) => {
            anyhow::bail!("{}", crate::t!("error-manifest-too-new"))
        }
        _ => Ok(()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    #[default]
    Mod,
    Game,
    Tool,
    Library,
    Link,
}

/// A hand-written project manifest (`mod.json`) for a mod, tool, or library.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectManifest {
    pub manifest_version: u32,
    #[serde(default)]
    pub kind: Kind,
    pub id: String,
    pub name: LocalizedText,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<LocalizedText>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub authors: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game: Option<String>,
    /// Repo whose releases carry this package's artifacts, as `github:owner/repo`.
    /// Defaults to the registry repo containing this file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Registry-pinned release for packages released outside this format
    /// (SPEC 13.1). Mutually exclusive with `channels`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_release: Option<PinnedRelease>,
    /// Platforms the mod runs on (`windows`, `macos`, `linux`), each
    /// optionally narrowed to one architecture (`macos/arm64`). Absent means
    /// every platform its game package declares user data for (SPEC 5.2).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub platforms: Vec<String>,
    /// This package's own tester password, as a salted hash (SPEC 2.3):
    /// its beta versions, and its listing when a registry lists it for
    /// testers only, answer to this password instead of the registry's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub testers: Option<crate::testers::PasswordHash>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub distributions: BTreeMap<String, DistributionSupport>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependencies: Vec<Dependency>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub channels: BTreeMap<String, Channel>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub install: Vec<Step>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_install: Vec<Step>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uninstall: Vec<Step>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cleanup_legacy: Vec<String>,
    /// Game files this package replaces, kept and put back on update and
    /// uninstall (SPEC 10.1).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preserve: Vec<PreserveEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub user_data: Vec<String>,
    /// Install-time choices steps can test with `option` conditions
    /// (SPEC 11.1).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<InstallOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<Settings>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<Action>,
    /// How to start the game with this mod loaded (SPEC 5): a step list of
    /// `run` / `open-url` / `notice` steps, usually one per platform.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub launch: Vec<Step>,
    /// Tools only: how an existing copy installed outside the manager is treated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict_policy: Option<String>,
    /// Dev-only block consumed by `loadstone package`; never emitted into loadstone-release.json.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub packaging: Option<Packaging>,
}

/// A game package: pure data, committed to a registry (or embedded in a mod).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GameManifest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_version: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<Kind>,
    pub id: String,
    pub name: LocalizedText,
    #[serde(default)]
    pub detect: Detect,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub user_data: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub paths: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Detect {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub markers: Vec<String>,
    /// Per-distribution detection data (`steam`, `epic`, `gog`, `itch`, ...),
    /// schema per distribution.
    #[serde(flatten)]
    pub distributions: BTreeMap<String, Value>,
}

/// A generated release manifest (`loadstone-release.json`), attached to a GitHub release.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReleaseManifest {
    pub manifest_version: u32,
    pub id: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_notes: Option<LocalizedText>,
    pub artifacts: Vec<ReleaseArtifact>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependencies: Vec<Dependency>,
    /// Platforms the mod runs on (`windows`, `macos`, `linux`), each
    /// optionally narrowed to one architecture (`macos/arm64`). Absent means
    /// every platform its game package declares user data for (SPEC 5.2).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub platforms: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub distributions: BTreeMap<String, DistributionSupport>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub install: Vec<Step>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uninstall: Vec<Step>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cleanup_legacy: Vec<String>,
    /// Game files this package replaces, kept and put back on update and
    /// uninstall (SPEC 10.1).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preserve: Vec<PreserveEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub user_data: Vec<String>,
    /// Install-time choices steps can test with `option` conditions
    /// (SPEC 11.1).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<InstallOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<Settings>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<Action>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub launch: Vec<Step>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict_policy: Option<String>,
    /// The Windows installer exe attached to this release, when one is. Kept
    /// for clients that predate `installers`, which only read this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installer: Option<InstallerInfo>,
    /// Every platform's standalone installer/manager build on this release;
    /// running builds pick their platform's to offer self-update.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub installers: Vec<InstallerInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseArtifact {
    pub file: String,
    pub sha256: String,
    /// Names this artifact so an `extract-archive` step can ask for it by
    /// `artifact`. The first matching artifact is always the primary one;
    /// every other matching artifact WITH an id is downloaded too (SPEC 13).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<Condition>,
}

/// A release's standalone installer/manager executable: asset name, the
/// Loadstone build it was made from (what a running binary compares its
/// own version against), and the hash the download must match.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallerInfo {
    pub file: String,
    pub loadstone_version: String,
    pub sha256: String,
    /// `windows` (an .exe) or `macos` (a zipped .app). Absent means windows:
    /// the legacy `installer` block only ever named an exe.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
}

impl InstallerInfo {
    pub fn platform(&self) -> &str {
        self.platform.as_deref().unwrap_or("windows")
    }
}

/// A release pinned in the package file itself, for upstreams that publish no
/// `loadstone-release.json` (SPEC 13.1).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PinnedRelease {
    pub version: String,
    /// Release tag on the source repo; defaults to `v{version}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    pub artifacts: Vec<ReleaseArtifact>,
}

/// A link file in a registry's `loadstone-packages/` directory: makes the
/// linked source's packages reachable through this registry (SPEC 2).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LinkEntry {
    pub kind: Kind,
    pub source: String,
    /// Optional allowlist of package ids resolvable through this link.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub packages: Vec<String>,
    /// Listed only for users who entered the registry's tester password
    /// (SPEC 2.3).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub testers: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DistributionSupport {
    Level(SupportLevel),
    Detailed {
        level: SupportLevel,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<LocalizedText>,
    },
}

impl DistributionSupport {
    pub fn level(&self) -> SupportLevel {
        match self {
            DistributionSupport::Level(l) => *l,
            DistributionSupport::Detailed { level, .. } => *level,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SupportLevel {
    Supported,
    Untested,
    Unsupported,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Dependency {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Channel {
    pub source: ChannelSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub include_prereleases: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChannelSource {
    Release,
    Branch,
}

/// One install/uninstall/action step. The `step` field selects the variant.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "step", rename_all = "kebab-case", rename_all_fields = "camelCase")]
pub enum Step {
    ExtractArchive {
        routes: Vec<Route>,
        /// Which release artifact to extract, by its `id`; the primary
        /// artifact when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        artifact: Option<String>,
        #[serde(flatten)]
        common: StepCommon,
    },
    CopyFiles {
        from: String,
        to: String,
        #[serde(flatten)]
        common: StepCommon,
    },
    EnsureDirs {
        paths: Vec<String>,
        #[serde(flatten)]
        common: StepCommon,
    },
    EditJson {
        file: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        create_if_missing: bool,
        ops: Vec<JsonOp>,
        #[serde(flatten)]
        common: StepCommon,
    },
    /// Set or remove keys in an INI-style config file (SPEC 9.12).
    EditIni {
        file: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        create_if_missing: bool,
        ops: Vec<IniOp>,
        #[serde(flatten)]
        common: StepCommon,
    },
    /// Set, add, or remove elements and attributes in an XML file
    /// (SPEC 9.14).
    EditXml {
        file: String,
        ops: Vec<XmlOp>,
        #[serde(flatten)]
        common: StepCommon,
    },
    DeleteFiles {
        paths: Vec<String>,
        #[serde(flatten)]
        common: StepCommon,
    },
    PickDirectory {
        id: String,
        prompt: LocalizedText,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        suggest: Option<String>,
        #[serde(flatten)]
        common: StepCommon,
    },
    Expect {
        checks: Vec<Check>,
        #[serde(flatten)]
        common: StepCommon,
    },
    /// Ask the user a question and bind the answer to `${var.<id>}` for the
    /// steps after it (`var` conditions test it). Without `choices` it is a
    /// yes/no question answering "yes" or "no".
    Ask {
        id: String,
        prompt: LocalizedText,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        choices: Vec<OptionChoice>,
        /// The preselected choice's value; the first choice when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        default: Option<String>,
        #[serde(flatten)]
        common: StepCommon,
    },
    Notice {
        message: LocalizedText,
        /// Text the frontend puts on the clipboard (e.g. a launch option
        /// line the user has to paste somewhere).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        clipboard: Option<String>,
        #[serde(flatten)]
        common: StepCommon,
    },
    /// Combine thin Mach-O files (one per CPU architecture) into one
    /// universal binary, then delete the inputs. macOS only in practice.
    MergeUniversalBinary {
        inputs: Vec<String>,
        output: String,
        #[serde(flatten)]
        common: StepCommon,
    },
    /// Start a program (inside the game folder or another allowed root)
    /// and return without waiting for it. For `launch` step lists.
    Run {
        program: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
        #[serde(flatten)]
        common: StepCommon,
    },
    /// Hand a `steam://` URL to the OS, e.g. `steam://rungameid/${steam.appId}`.
    OpenUrl {
        url: String,
        #[serde(flatten)]
        common: StepCommon,
    },
}

impl Step {
    pub fn name(&self) -> &'static str {
        match self {
            Step::ExtractArchive { .. } => "extract-archive",
            Step::CopyFiles { .. } => "copy-files",
            Step::EnsureDirs { .. } => "ensure-dirs",
            Step::EditJson { .. } => "edit-json",
            Step::EditIni { .. } => "edit-ini",
            Step::EditXml { .. } => "edit-xml",
            Step::DeleteFiles { .. } => "delete-files",
            Step::PickDirectory { .. } => "pick-directory",
            Step::Expect { .. } => "expect",
            Step::Ask { .. } => "ask",
            Step::Notice { .. } => "notice",
            Step::MergeUniversalBinary { .. } => "merge-universal-binary",
            Step::Run { .. } => "run",
            Step::OpenUrl { .. } => "open-url",
        }
    }

    pub fn common(&self) -> &StepCommon {
        match self {
            Step::ExtractArchive { common, .. }
            | Step::CopyFiles { common, .. }
            | Step::EnsureDirs { common, .. }
            | Step::EditJson { common, .. }
            | Step::EditIni { common, .. }
            | Step::EditXml { common, .. }
            | Step::DeleteFiles { common, .. }
            | Step::PickDirectory { common, .. }
            | Step::Expect { common, .. }
            | Step::Ask { common, .. }
            | Step::Notice { common, .. }
            | Step::MergeUniversalBinary { common, .. }
            | Step::Run { common, .. }
            | Step::OpenUrl { common, .. } => common,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StepCommon {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<Condition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires: Option<Requires>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Condition {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub distribution: Option<StringOrList>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<StringOrList>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<StringOrList>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_exists: Option<String>,
    /// Holds while any of these processes runs (executable names, matched
    /// case-insensitively, a trailing `.exe` ignored).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_running: Option<StringOrList>,
    /// Holds when the game's Steam launch options (for `detect.steam.appId`,
    /// most recent Steam user) contain this text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steam_launch_options: Option<String>,
    /// Holds when the JSON file `file` has a value at `path` (edit-json
    /// path syntax, selectors allowed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub json_has: Option<JsonHas>,
    /// Holds when a file matching `file` contains `text` (byte-for-byte).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_contains: Option<FileContains>,
    /// Holds when every named install option (SPEC 11.1) has the given
    /// value, or one of the listed values.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub option: BTreeMap<String, StringOrList>,
    /// Holds when every named step variable (an `ask` answer, or a
    /// pick-directory path) has the given value, or one of the listed
    /// values. A variable no step has bound holds for nothing.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub var: BTreeMap<String, StringOrList>,
    /// Holds when the nested condition does not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not: Option<Box<Condition>>,
}

/// One `preserve` entry: a path or glob, or an object adding `as` (where
/// the original is kept, for mods that load it under another name) and
/// `when`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PreserveEntry {
    Path(String),
    Detailed {
        path: String,
        #[serde(default, rename = "as", skip_serializing_if = "Option::is_none")]
        keep_as: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        when: Option<Box<Condition>>,
    },
}

impl PreserveEntry {
    pub fn path(&self) -> &str {
        match self {
            PreserveEntry::Path(p) | PreserveEntry::Detailed { path: p, .. } => p,
        }
    }
    pub fn keep_as(&self) -> Option<&str> {
        match self {
            PreserveEntry::Path(_) => None,
            PreserveEntry::Detailed { keep_as, .. } => keep_as.as_deref(),
        }
    }
    pub fn when(&self) -> Option<&Condition> {
        match self {
            PreserveEntry::Path(_) => None,
            PreserveEntry::Detailed { when, .. } => when.as_deref(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonHas {
    pub file: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileContains {
    /// Path or glob; any matching file may contain the text.
    pub file: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum StringOrList {
    One(String),
    Many(Vec<String>),
}

impl StringOrList {
    pub fn iter(&self) -> Box<dyn Iterator<Item = &str> + '_> {
        match self {
            StringOrList::One(s) => Box::new(std::iter::once(s.as_str())),
            StringOrList::Many(v) => Box::new(v.iter().map(String::as_str)),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Requires {
    /// Any condition (the same keys as `when`); the step fails, or with
    /// `retryable` asks, while it does not hold.
    #[serde(flatten)]
    pub condition: Condition,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_missing: Option<LocalizedText>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retryable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Route {
    pub from: String,
    pub to: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<Condition>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Check {
    /// Any condition (the same keys as `when`).
    #[serde(flatten)]
    pub condition: Condition,
    pub message: LocalizedText,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonOp {
    pub op: JsonOpKind,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
    /// When the path's selectors match no element, skip the op instead of
    /// failing (SPEC 9.4).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub optional: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum JsonOpKind {
    Set,
    Ensure,
    AppendUnique,
    RemoveValue,
    RemoveKey,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IniOp {
    pub op: IniOpKind,
    /// The `[section]` holding the key; absent means the first matching key
    /// anywhere in the file (a missing key is then appended at the end).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section: Option<String>,
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum IniOpKind {
    Set,
    RemoveKey,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct XmlOp {
    pub op: XmlOpKind,
    /// Element names from the root, separated by `/`, each optionally
    /// narrowed by `[@attr=value]` or `[.=text]` selectors (SPEC 9.14).
    pub path: String,
    /// The attribute `set` or `remove` addresses instead of the element.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribute: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
    /// When the path matches no element (for `append-unique`, no parent),
    /// skip the op instead of failing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub optional: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum XmlOpKind {
    Set,
    AppendUnique,
    Remove,
}

/// An install option (SPEC 11.1): a choice made when installing that
/// decides what gets installed, unlike a setting, which the mod reads at
/// runtime.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallOption {
    pub id: String,
    pub label: LocalizedText,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<LocalizedText>,
    pub choices: Vec<OptionChoice>,
    /// The preselected choice's value; the first choice when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
}

impl InstallOption {
    pub fn default_index(&self) -> usize {
        self.default
            .as_deref()
            .and_then(|d| self.choices.iter().position(|c| c.value == d))
            .unwrap_or(0)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OptionChoice {
    pub value: String,
    pub label: LocalizedText,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<LocalizedText>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    pub storage: SettingsStorage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<LocalizedText>,
    pub entries: Vec<SettingEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SettingsStorage {
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingEntry {
    pub id: String,
    #[serde(rename = "type")]
    pub entry_type: SettingType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
    pub label: LocalizedText,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<LocalizedText>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub prompt_on_install: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<ChoiceOption>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SettingType {
    Boolean,
    String,
    Number,
    Choice,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChoiceOption {
    pub value: Value,
    pub label: LocalizedText,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Action {
    pub id: String,
    pub label: LocalizedText,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<LocalizedText>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled_when: Option<Condition>,
    pub steps: Vec<Step>,
}

/// Dev-only packaging configuration read by `loadstone package`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Packaging {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<PackagingArtifact>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackagingArtifact {
    /// Path to the built artifact, relative to the manifest's directory.
    pub file: String,
    /// Carried into the release artifact, so steps can extract it by name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<Condition>,
}
