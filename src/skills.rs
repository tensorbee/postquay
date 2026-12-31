//! Project-local runtime skill installation (F-050).
//!
//! `postquay skills plan|install|update|uninstall` writes the bundled
//! `postquay` and `postquay-coordinator` skills into one project's host
//! discovery roots. It never touches a user-global host directory, never
//! overwrites a user edit without `--force`, and proves ownership only through
//! the sidecar manifest `.postquay/skills.json`. Nothing here reads a
//! credential, a journal, a message or any content beyond the bundled skill
//! text it installs.

use crate::attachments::validate_relative_path;
use crate::domain::ErrorBody;
use crate::ipc;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};
use uuid::Uuid;

/// The sidecar manifest format version.
const MANIFEST_VERSION: u32 = 1;
/// The project-local state directory and manifest name.
const MANIFEST_DIR: &str = ".postquay";
const MANIFEST_FILE: &str = "skills.json";
const UPDATE_FILE: &str = "skills-update.json";
const UPDATE_RECORD_VERSION: u32 = 1;
const MAX_UPDATE_RECORD: u64 = 2 * 1024 * 1024;
/// The advisory lock serialising manifest read-modify-write runs.
const LOCK_FILE: &str = "skills.lock";
/// A bounded per-file unified diff in `plan`.
const MAX_DIFF_BYTES: usize = 16 * 1024;
/// The private namespace for temp files written beside a target.
const TEMP_PREFIX: &str = ".postquay-tmp-";
/// How long a mutating command waits for another one's manifest lock. An
/// install writes a few dozen files, which takes seconds on a busy computer.
const LOCK_WAIT: Duration = Duration::from_secs(30);
/// Skill files and the manifest are owner-only.
#[cfg_attr(not(unix), allow(dead_code))]
const FILE_MODE: u32 = 0o600;

/// The two bundled skills, installed as sibling folders under one root.
pub const SKILLS: &[&str] = &["postquay", "postquay-coordinator"];
/// Every bundled skill file, relative to its skill folder.
pub const FILES: &[&str] = &["SKILL.md", "agents/openai.yaml"];

/// One deterministic host-to-root map. A shared root is one manifest entry.
pub const ALL_ROOTS: &[(&str, &[&str])] = &[
    (".agents/skills", &["antigravity", "codex", "opencode"]),
    (".claude/skills", &["claude-code"]),
    (".grok/skills", &["grok"]),
    (".omp/skills", &["omp"]),
    (".pi/skills", &["pi"]),
];

/// The four bundled files. `include_str!` keeps the binary self-contained and
/// the digest is computed at runtime, so there is no build script.
const BUNDLED: &[(&str, &str, &str)] = &[
    (
        "postquay",
        "SKILL.md",
        include_str!("../skills/postquay/SKILL.md"),
    ),
    (
        "postquay",
        "agents/openai.yaml",
        include_str!("../skills/postquay/agents/openai.yaml"),
    ),
    (
        "postquay-coordinator",
        "SKILL.md",
        include_str!("../skills/postquay-coordinator/SKILL.md"),
    ),
    (
        "postquay-coordinator",
        "agents/openai.yaml",
        include_str!("../skills/postquay-coordinator/agents/openai.yaml"),
    ),
];

/// The one command a run performs.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Plan,
    Install,
    Update,
    Uninstall,
}

/// A manifest root entry: one distinct host discovery root.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct RootEntry {
    root: String,
    hosts: Vec<String>,
    skills: BTreeMap<String, SkillEntry>,
    installed_at: String,
}

/// One skill's recorded version and per-file digests.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SkillEntry {
    version: String,
    files: BTreeMap<String, String>,
}

/// The sidecar manifest.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Manifest {
    version: u32,
    roots: Vec<RootEntry>,
}

impl Manifest {
    fn empty() -> Self {
        Self {
            version: MANIFEST_VERSION,
            roots: Vec::new(),
        }
    }

    fn entry(&self, root: &str) -> Option<&RootEntry> {
        self.roots.iter().find(|entry| entry.root == root)
    }
}

#[derive(Serialize, Deserialize)]
struct PendingUpdate {
    version: u32,
    before: String,
    manifest: Manifest,
    files: Vec<UpdateFile>,
}

#[derive(Serialize, Deserialize)]
struct UpdateFile {
    path: String,
    before: Option<String>,
    contents: String,
}

/// What a manifest path holds.
enum ManifestState {
    Missing,
    Corrupt,
    Valid(Manifest),
}

impl ManifestState {
    fn entries(&self) -> Option<&Manifest> {
        match self {
            Self::Valid(manifest) => Some(manifest),
            Self::Missing | Self::Corrupt => None,
        }
    }
}

/// Which roots and hosts one run targets.
enum Selection {
    /// `--host HOST` or `--host all`.
    Explicit(Vec<(&'static str, Vec<&'static str>)>),
    /// No `--host`: the roots already present in the project.
    Default,
}

/// One target file and the state found before any write.
struct FileStatus {
    skill: &'static str,
    file: &'static str,
    /// Project-relative path, joined with `/`.
    path: String,
    /// The canonical absolute target path.
    abs: PathBuf,
    /// `missing`, `unchanged`, `update_available`, `modified` or `unmanaged`.
    state: &'static str,
    /// The digest recorded in the manifest, when the file is managed.
    recorded: Option<String>,
    installed_digest: Option<String>,
    /// The digest of the bundled bytes.
    bundled_digest: String,
    /// A bounded diff of the installed bytes against the bundled bytes.
    diff: Option<String>,
}

/// Resolve one host name to its project-relative root, or `unsupported_host`.
fn root_for(host: &str) -> Result<&'static str, ErrorBody> {
    ALL_ROOTS
        .iter()
        .find(|(_, hosts)| hosts.contains(&host))
        .map(|(root, _)| *root)
        .ok_or_else(ErrorBody::unsupported_host)
}

/// The canonical static spelling of one known host name.
fn static_host(host: &str) -> Result<&'static str, ErrorBody> {
    ALL_ROOTS
        .iter()
        .flat_map(|(_, hosts)| hosts.iter())
        .copied()
        .find(|candidate| *candidate == host)
        .ok_or_else(ErrorBody::unsupported_host)
}

/// The hosts that discover one root.
#[cfg(test)]
fn hosts_for_root(root: &str) -> Option<&'static [&'static str]> {
    ALL_ROOTS
        .iter()
        .find(|(candidate, _)| *candidate == root)
        .map(|(_, hosts)| *hosts)
}

/// Parse `--host` into a selection.
fn selection(host: Option<&str>) -> Result<Selection, ErrorBody> {
    match host {
        None => Ok(Selection::Default),
        Some("all") => Ok(Selection::Explicit(
            ALL_ROOTS
                .iter()
                .map(|(root, hosts)| (*root, hosts.to_vec()))
                .collect(),
        )),
        Some(host) => Ok(Selection::Explicit(vec![(
            root_for(host)?,
            vec![static_host(host)?],
        )])),
    }
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// The digest of the whole bundle: the SHA-256 of the concatenated per-file
/// digests.
pub fn bundle_digest() -> String {
    let mut hasher = Sha256::new();
    for (_, _, content) in BUNDLED {
        hasher.update(sha256(content.as_bytes()).as_bytes());
    }
    format!("{:x}", hasher.finalize())
}

/// `CARGO_PKG_VERSION` plus the first 12 bundle digest characters.
pub fn bundle_version() -> String {
    format!("{}+{}", env!("CARGO_PKG_VERSION"), &bundle_digest()[..12])
}

/// The bundled bytes of one skill file.
fn bundled_content(skill: &str, file: &str) -> &'static str {
    BUNDLED
        .iter()
        .find(|(candidate_skill, candidate_file, _)| {
            *candidate_skill == skill && *candidate_file == file
        })
        .map(|(_, _, content)| *content)
        .unwrap_or("")
}

fn invalid_project() -> ErrorBody {
    ErrorBody::invalid_project()
}

fn write_failed() -> ErrorBody {
    ErrorBody::write_failed()
}

/// Canonicalise the project once. A project path that is itself a symlink is
/// accepted because the canonical root becomes the containment boundary, but a
/// parent traversal is refused and nothing outside the canonical root is ever
/// opened.
fn canonical_project(project: Option<&str>) -> Result<PathBuf, ErrorBody> {
    let raw = project.unwrap_or(".");
    if raw.is_empty() {
        return Err(invalid_project());
    }
    let path = Path::new(raw);
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(invalid_project());
    }
    let canonical = fs::canonicalize(path).map_err(|_| invalid_project())?;
    let metadata = fs::metadata(&canonical).map_err(|_| invalid_project())?;
    if !metadata.is_dir() {
        return Err(invalid_project());
    }
    Ok(canonical)
}

fn is_within(root: &Path, path: &Path) -> bool {
    path == root || path.starts_with(root)
}

/// Resolve a project-relative path without creating anything. Every existing
/// component must be a real directory or file inside the canonical project
/// root; a symlink or reparse point, a path escape or a component that resolves
/// outside the root is `invalid_project`.
fn safe_path(root: &Path, relative: &str) -> Result<PathBuf, ErrorBody> {
    validate_relative_path(relative).map_err(|_| invalid_project())?;
    let components: Vec<&str> = relative.split('/').collect();
    let mut current = root.to_path_buf();
    for (index, component) in components.iter().enumerate() {
        let last = index + 1 == components.len();
        let next = current.join(component);
        ipc::refuse_reparse(&next, "skills target").map_err(|_| invalid_project())?;
        match fs::symlink_metadata(&next) {
            Ok(metadata) if metadata.is_dir() => {
                let canonical = fs::canonicalize(&next).map_err(|_| invalid_project())?;
                if !is_within(root, &canonical) {
                    return Err(invalid_project());
                }
                current = canonical;
            }
            Ok(_) if last => current = next,
            Ok(_) => return Err(invalid_project()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => current = next,
            Err(_) => return Err(invalid_project()),
        }
    }
    Ok(current)
}

/// Resolve a project-relative directory, creating any missing component. Each
/// created or existing component is re-checked after canonicalisation so a
/// symlink or a race cannot redirect a write outside the project.
pub(crate) fn ensure_dir(root: &Path, relative: &str) -> Result<PathBuf, ErrorBody> {
    validate_relative_path(relative).map_err(|_| invalid_project())?;
    let mut current = root.to_path_buf();
    for component in relative.split('/') {
        let next = current.join(component);
        ipc::refuse_reparse(&next, "skills target").map_err(|_| invalid_project())?;
        match fs::symlink_metadata(&next) {
            Ok(metadata) => {
                if !metadata.is_dir() {
                    return Err(invalid_project());
                }
                let canonical = fs::canonicalize(&next).map_err(|_| invalid_project())?;
                if !is_within(root, &canonical) {
                    return Err(invalid_project());
                }
                current = canonical;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match fs::create_dir(&next) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(_) => return Err(write_failed()),
                }
                let canonical = fs::canonicalize(&next).map_err(|_| write_failed())?;
                if !is_within(root, &canonical) {
                    let _ = fs::remove_dir(&next);
                    return Err(invalid_project());
                }
                current = canonical;
            }
            Err(_) => return Err(write_failed()),
        }
    }
    Ok(current)
}

/// Read one target file. A symlink, a directory or a read failure is refused;
/// an absent file is `None`.
pub(crate) fn read_target(path: &Path) -> Result<Option<Vec<u8>>, ErrorBody> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => {
            fs::read(path).map(Some).map_err(|_| invalid_project())
        }
        Ok(_) => Err(invalid_project()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(invalid_project()),
    }
}

/// Remove stale temp files left by an interrupted run in a directory we are
/// about to write into. Only this module's own namespace is touched.
fn clean_temps(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with(TEMP_PREFIX) {
            continue;
        }
        if entry
            .file_type()
            .map(|kind| kind.is_file())
            .unwrap_or(false)
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Write bytes with a temp file plus `fs::rename` in the target directory. A
/// failure removes the temp and leaves the previous file intact.
pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), ErrorBody> {
    let dir = path.parent().ok_or_else(write_failed)?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let temp = dir.join(format!("{TEMP_PREFIX}{name}-{}", Uuid::new_v4().simple()));
    let outcome = write_temp(&temp, bytes).and_then(|()| fs::rename(&temp, path));
    if outcome.is_err() {
        let _ = fs::remove_file(&temp);
        return Err(write_failed());
    }
    Ok(())
}

fn write_temp(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(FILE_MODE);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

/// Create `.postquay` (owner-only on Unix) and take the advisory manifest lock.
pub(crate) struct ManifestLock {
    _file: File,
}

pub(crate) fn ensure_state_dir(root: &Path) -> Result<PathBuf, ErrorBody> {
    let dir = ensure_dir(root, MANIFEST_DIR)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).map_err(|_| write_failed())?;
    }
    Ok(dir)
}

pub(crate) fn lock_manifest(state_dir: &Path) -> Result<ManifestLock, ErrorBody> {
    let path = state_dir.join(LOCK_FILE);
    ipc::refuse_reparse(&path, "skills lock").map_err(|_| invalid_project())?;
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(FILE_MODE);
    }
    let file = options.open(&path).map_err(|_| write_failed())?;
    let deadline = Instant::now() + LOCK_WAIT;
    loop {
        match file.try_lock() {
            Ok(()) => {
                // No other mutation is running now, so any temp file left here
                // is from a crashed run and safe to remove.
                clean_temps(state_dir);
                return Ok(ManifestLock { _file: file });
            }
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(ErrorBody::new(
                    "write_failed",
                    true,
                    "Another skills command is still running in this project. Nothing was changed; try again when it has finished.",
                ));
            }
            Err(_) => return Err(write_failed()),
        }
    }
}

fn manifest_path(root: &Path) -> Result<PathBuf, ErrorBody> {
    safe_path(root, &format!("{MANIFEST_DIR}/{MANIFEST_FILE}"))
}

fn load_manifest(root: &Path) -> Result<ManifestState, ErrorBody> {
    let path = manifest_path(root)?;
    match fs::symlink_metadata(&path) {
        Ok(metadata) => {
            if !metadata.is_file() {
                return Err(invalid_project());
            }
            match fs::read(&path) {
                Ok(bytes) => match serde_json::from_slice::<Manifest>(&bytes) {
                    Ok(manifest) if manifest.version == MANIFEST_VERSION => {
                        Ok(ManifestState::Valid(manifest))
                    }
                    _ => Ok(ManifestState::Corrupt),
                },
                Err(_) => Ok(ManifestState::Corrupt),
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(ManifestState::Missing),
        Err(_) => Err(invalid_project()),
    }
}

fn manifest_bytes(manifest: &Manifest) -> Result<Vec<u8>, ErrorBody> {
    let mut manifest = manifest.clone();
    manifest
        .roots
        .sort_by(|left, right| left.root.cmp(&right.root));
    for entry in &mut manifest.roots {
        entry.hosts.sort();
        entry.hosts.dedup();
    }
    serde_json::to_vec_pretty(&manifest).map_err(|_| write_failed())
}

fn save_manifest(root: &Path, manifest: &Manifest) -> Result<(), ErrorBody> {
    atomic_write(&manifest_path(root)?, &manifest_bytes(manifest)?)
}

fn update_path(project: &Path) -> Result<PathBuf, ErrorBody> {
    safe_path(project, &format!("{MANIFEST_DIR}/{UPDATE_FILE}"))
}

fn pending_update(project: &Path) -> Result<Option<PendingUpdate>, ErrorBody> {
    let path = update_path(project)?;
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_file() && metadata.len() <= MAX_UPDATE_RECORD => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        _ => return Err(invalid_project()),
    }
    let mut bytes = Vec::new();
    File::open(path)
        .map_err(|_| write_failed())?
        .take(MAX_UPDATE_RECORD + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| write_failed())?;
    if bytes.len() as u64 > MAX_UPDATE_RECORD {
        return Err(invalid_project());
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| invalid_project())
}

fn target_digest<'a>(manifest: &'a Manifest, path: &str) -> Option<&'a str> {
    for (root, _) in ALL_ROOTS {
        let Some(rest) = path
            .strip_prefix(*root)
            .and_then(|rest| rest.strip_prefix('/'))
        else {
            continue;
        };
        let (skill, file) = rest.split_once('/')?;
        if SKILLS.contains(&skill) && FILES.contains(&file) {
            return manifest
                .entry(root)?
                .skills
                .get(skill)?
                .files
                .get(file)
                .map(String::as_str);
        }
    }
    None
}

fn update_pending() -> ErrorBody {
    ErrorBody::new(
        "write_failed",
        true,
        "A skill update is incomplete. Check project storage and run postquay skills update to resume it.",
    )
}

fn recovery_conflict(path: String) -> ErrorBody {
    ErrorBody::new(
        "skill_conflict",
        false,
        "A file changed during an interrupted skill update. Review the file and the saved update before retrying.",
    )
    .with_details(json!({"paths": [path], "update_record": format!("{MANIFEST_DIR}/{UPDATE_FILE}")}))
}

fn finish_update(
    project: &Path,
    pending: &PendingUpdate,
    mut write_file: impl FnMut(&Path, &[u8]) -> Result<(), ErrorBody>,
) -> Result<(), ErrorBody> {
    if pending.version != UPDATE_RECORD_VERSION
        || pending.manifest.version != MANIFEST_VERSION
        || pending.files.is_empty()
        || pending.files.len() > ALL_ROOTS.len() * SKILLS.len() * FILES.len()
    {
        return Err(invalid_project());
    }
    let path = update_path(project)?;
    let state_dir = path.parent().ok_or_else(invalid_project)?;
    let manifest = load_manifest(project)?;
    let existing = manifest.entries().ok_or_else(ErrorBody::skill_unmanaged)?;
    let current = sha256(&manifest_bytes(existing)?);
    if current != pending.before && current != sha256(&manifest_bytes(&pending.manifest)?) {
        return Err(recovery_conflict(format!("{MANIFEST_DIR}/{MANIFEST_FILE}")));
    }

    // Check all targets before changing anything, including targets already
    // written by the interrupted run. A concurrent user edit stays theirs.
    let mut paths = BTreeSet::new();
    let mut writes = Vec::new();
    for file in &pending.files {
        let content = file.contents.as_bytes();
        let wanted = sha256(content);
        if !paths.insert(&file.path)
            || target_digest(&pending.manifest, &file.path) != Some(wanted.as_str())
        {
            return Err(invalid_project());
        }
        let target = safe_path(project, &file.path)?;
        let actual = read_target(&target)?.as_deref().map(sha256);
        if actual == file.before {
            writes.push((target, file));
        } else if actual.as_deref() != Some(wanted.as_str()) {
            return Err(recovery_conflict(file.path.clone()));
        }
    }
    for (target, file) in writes {
        let (relative, _) = file.path.rsplit_once('/').ok_or_else(invalid_project)?;
        let directory = ensure_dir(project, relative)?;
        clean_temps(&directory);
        write_file(&target, file.contents.as_bytes()).map_err(|_| update_pending())?;
    }
    for path in paths {
        let target = safe_path(project, path)?;
        for directory in target.ancestors().skip(1) {
            crate::backup::sync_dir(directory).map_err(|_| update_pending())?;
            if directory == project {
                break;
            }
        }
    }
    save_manifest(project, &pending.manifest).map_err(|_| update_pending())?;
    crate::backup::sync_dir(state_dir).map_err(|_| update_pending())?;
    fs::remove_file(&path).map_err(|_| update_pending())?;
    crate::backup::sync_dir(state_dir).map_err(|_| update_pending())
}

fn remove_manifest(root: &Path) -> Result<(), ErrorBody> {
    let path = manifest_path(root)?;
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(write_failed()),
    }
}

fn now_text() -> String {
    crate::server::events::rfc3339_utc(SystemTime::now())
}

/// The roots a run targets, paired with the hosts to register.
fn selected_roots(
    selection: &Selection,
    manifest: &ManifestState,
    project: &Path,
) -> Result<Vec<(&'static str, Vec<String>)>, ErrorBody> {
    match selection {
        Selection::Explicit(list) => Ok(list
            .iter()
            .map(|(root, hosts)| (*root, hosts.iter().map(|host| (*host).to_owned()).collect()))
            .collect()),
        Selection::Default => {
            let mut roots = Vec::new();
            for (root, hosts) in ALL_ROOTS {
                let dir = safe_path(project, root)?;
                let present = fs::metadata(&dir)
                    .map(|meta| meta.is_dir())
                    .unwrap_or(false);
                let entry = manifest.entries().and_then(|state| state.entry(root));
                if present || entry.is_some() {
                    let registered = entry
                        .map(|entry| entry.hosts.clone())
                        .unwrap_or_else(|| hosts.iter().map(|host| (*host).to_owned()).collect());
                    roots.push((*root, registered));
                }
            }
            Ok(roots)
        }
    }
}

/// Refuse an empty target set: install and plan need an existing host root,
/// while update and uninstall need an ownership entry.
/// The same for a run that changes what is already installed: without `--host`
/// that is every root in the manifest. A folder that only another program put
/// there is not ours to update or remove.
fn managed_roots(
    selection: &Selection,
    manifest: &ManifestState,
    project: &Path,
) -> Result<Vec<(&'static str, Vec<String>)>, ErrorBody> {
    if !matches!(selection, Selection::Default) {
        return selected_roots(selection, manifest, project);
    }
    let mut roots = Vec::new();
    for (root, _) in ALL_ROOTS {
        if let Some(entry) = manifest.entries().and_then(|state| state.entry(root)) {
            safe_path(project, root)?;
            roots.push((*root, entry.hosts.clone()));
        }
    }
    Ok(roots)
}

fn require_roots(
    roots: Vec<(&'static str, Vec<String>)>,
    action: Action,
    manifest: &ManifestState,
) -> Result<Vec<(&'static str, Vec<String>)>, ErrorBody> {
    if !roots.is_empty() {
        return Ok(roots);
    }
    match action {
        Action::Update | Action::Uninstall if manifest.entries().is_none() => {
            Err(ErrorBody::skill_unmanaged())
        }
        _ => Err(ErrorBody::host_required()),
    }
}

/// Inspect every bundled file of one root against the manifest and the disk.
fn inspect_root(
    project: &Path,
    root: &str,
    entry: Option<&RootEntry>,
) -> Result<Vec<FileStatus>, ErrorBody> {
    let mut files = Vec::new();
    for skill in SKILLS {
        let skill_entry = entry.and_then(|entry| entry.skills.get(*skill));
        for file in FILES {
            let relative = format!("{root}/{skill}/{file}");
            let abs = safe_path(project, &relative)?;
            let current = read_target(&abs)?;
            let bundled = bundled_content(skill, file);
            let bundled_digest = sha256(bundled.as_bytes());
            let recorded = skill_entry
                .and_then(|entry| entry.files.get(*file))
                .cloned();
            let installed_digest = current.as_deref().map(sha256);
            let state = match (&recorded, &installed_digest) {
                (None, None) => "missing",
                (None, Some(_)) => "unmanaged",
                (Some(_), None) => "missing",
                (Some(recorded), Some(digest)) => {
                    if *digest == bundled_digest {
                        if *recorded == bundled_digest {
                            "unchanged"
                        } else {
                            "update_available"
                        }
                    } else if digest == recorded {
                        "update_available"
                    } else {
                        "modified"
                    }
                }
            };
            let diff = match state {
                "modified" | "update_available" => current
                    .as_ref()
                    .and_then(|bytes| unified_diff(bytes, bundled.as_bytes(), &relative)),
                _ => None,
            };
            files.push(FileStatus {
                skill,
                file,
                path: relative,
                abs,
                state,
                recorded,
                installed_digest,
                bundled_digest,
                diff,
            });
        }
    }
    Ok(files)
}

/// `absent` when nothing exists, `installed` when every managed file matches
/// its recorded digest, `partial` otherwise.
fn root_state(entry: Option<&RootEntry>, files: &[FileStatus]) -> &'static str {
    match entry {
        None => {
            if files.iter().any(|file| file.state != "missing") {
                "partial"
            } else {
                "absent"
            }
        }
        Some(_) => {
            let consistent = files
                .iter()
                .all(|file| matches!(file.state, "unchanged" | "update_available"));
            if consistent { "installed" } else { "partial" }
        }
    }
}

fn file_value(file: &FileStatus) -> Value {
    let mut value = Map::new();
    value.insert("path".into(), json!(file.path));
    value.insert("state".into(), json!(file.state));
    value.insert("installed_digest".into(), json!(file.recorded));
    value.insert("bundled_digest".into(), json!(file.bundled_digest));
    if let Some(diff) = &file.diff {
        value.insert("diff".into(), json!(diff));
    }
    Value::Object(value)
}

fn skill_values(files: &[FileStatus], skills: &[&str]) -> Value {
    let mut values = Vec::new();
    for skill in skills {
        let skill_files: Vec<Value> = files
            .iter()
            .filter(|file| file.skill == *skill)
            .map(file_value)
            .collect();
        values.push(json!({
            "skill": skill,
            "version": bundle_version(),
            "files": skill_files,
        }));
    }
    Value::Array(values)
}

/// Build a `plan` result. This function never creates a file or directory.
fn plan(
    project: &Path,
    selection: &Selection,
    manifest: &ManifestState,
) -> Result<Value, ErrorBody> {
    let roots = require_roots(
        selected_roots(selection, manifest, project)?,
        Action::Plan,
        manifest,
    )?;
    let mut summary = [0usize; 5];
    let mut root_values = Vec::new();
    for (root, requested) in roots {
        let entry = manifest.entries().and_then(|state| state.entry(root));
        let files = inspect_root(project, root, entry)?;
        for file in &files {
            match file.state {
                "missing" => summary[0] += 1,
                "unchanged" => summary[1] += 1,
                "update_available" => summary[2] += 1,
                "modified" => summary[3] += 1,
                "unmanaged" => summary[4] += 1,
                _ => {}
            }
        }
        let hosts = entry.map(|entry| entry.hosts.clone()).unwrap_or(requested);
        root_values.push(json!({
            "root": root,
            "hosts": hosts,
            "state": root_state(entry, &files),
            "skills": skill_values(&files, SKILLS),
        }));
    }
    Ok(json!({
        "project": project.display().to_string(),
        "version": bundle_version(),
        "digest": bundle_digest(),
        "roots": root_values,
        "summary": {
            "missing": summary[0],
            "unchanged": summary[1],
            "update_available": summary[2],
            "modified": summary[3],
            "unmanaged": summary[4],
        },
    }))
}

/// What one file needs during install or update.
fn write_plan(state: &str, force: bool) -> Option<&'static str> {
    match state {
        "missing" | "update_available" => Some("written"),
        "unchanged" => None,
        "modified" if force => Some("overwritten"),
        "unmanaged" if force => Some("adopted"),
        _ => None,
    }
}

/// Write one target file, creating its directories first.
fn write_target(project: &Path, status: &FileStatus) -> Result<(), ErrorBody> {
    let parent = status
        .path
        .rsplit_once('/')
        .map(|(parent, _)| parent)
        .ok_or_else(write_failed)?;
    let dir = ensure_dir(project, parent)?;
    clean_temps(&dir);
    atomic_write(
        &status.abs,
        bundled_content(status.skill, status.file).as_bytes(),
    )
}

/// The manifest entry a finished install leaves behind.
fn installed_entry(root: &str, hosts: &[String], installed_at: String) -> RootEntry {
    let mut skills = BTreeMap::new();
    for skill in SKILLS {
        let mut files = BTreeMap::new();
        for file in FILES {
            files.insert(
                (*file).to_owned(),
                sha256(bundled_content(skill, file).as_bytes()),
            );
        }
        skills.insert(
            (*skill).to_owned(),
            SkillEntry {
                version: bundle_version(),
                files,
            },
        );
    }
    RootEntry {
        root: root.to_owned(),
        hosts: hosts.to_vec(),
        skills,
        installed_at,
    }
}

/// Install the bundle into the selected roots.
fn install(
    project: &Path,
    selection: &Selection,
    manifest_state: ManifestState,
    force: bool,
) -> Result<Value, ErrorBody> {
    let roots = require_roots(
        selected_roots(selection, &manifest_state, project)?,
        Action::Install,
        &manifest_state,
    )?;
    let mut planned = Vec::new();
    for (root, requested) in roots {
        let entry = manifest_state.entries().and_then(|state| state.entry(root));
        let files = inspect_root(project, root, entry)?;
        let mut hosts = entry.map(|entry| entry.hosts.clone()).unwrap_or_default();
        for host in requested {
            if !hosts.contains(&host) {
                hosts.push(host);
            }
        }
        hosts.sort();
        hosts.dedup();
        planned.push((
            root,
            hosts,
            files,
            entry.map(|entry| entry.installed_at.clone()),
        ));
    }

    let conflicts: Vec<String> = planned
        .iter()
        .flat_map(|(_, _, files, _)| {
            files
                .iter()
                .filter(|file| matches!(file.state, "modified" | "unmanaged") && !force)
                .map(|file| file.path.clone())
        })
        .collect();
    if !conflicts.is_empty() {
        return Err(ErrorBody::skill_conflict(conflicts));
    }

    let mut manifest = match manifest_state {
        ManifestState::Valid(manifest) => manifest,
        ManifestState::Missing | ManifestState::Corrupt => Manifest::empty(),
    };
    // Written down first where nothing was installed yet: if this run stops
    // halfway, its files are known as ours and the next one can go on.
    let mut intended = false;
    for (root, hosts, _, installed_at) in &planned {
        if installed_at.is_none() {
            manifest
                .roots
                .push(installed_entry(root, hosts, now_text()));
            intended = true;
        }
    }
    if intended {
        save_manifest(project, &manifest)?;
    }
    let mut wrote = false;
    let mut root_values = Vec::new();
    for (root, hosts, files, installed_at) in &planned {
        let mut actions = Vec::new();
        for status in files {
            let action = write_plan(status.state, force);
            if action.is_some() {
                write_target(project, status)?;
                wrote = true;
            }
            actions.push(action.unwrap_or("unchanged"));
        }
        let entry = installed_entry(root, hosts, installed_at.clone().unwrap_or_else(now_text));
        match manifest
            .roots
            .iter()
            .position(|candidate| candidate.root == *root)
        {
            Some(index) => manifest.roots[index] = entry,
            None => manifest.roots.push(entry),
        }
        root_values.push(json!({
            "root": root,
            "hosts": hosts,
            "skills": skill_values_with_actions(files, &actions, SKILLS),
        }));
    }
    save_manifest(project, &manifest)?;
    Ok(json!({
        "project": project.display().to_string(),
        "version": bundle_version(),
        "digest": bundle_digest(),
        "state": if wrote { "installed" } else { "unchanged" },
        "roots": root_values,
    }))
}

/// Per-file values for install and update results.
fn skill_values_with_actions(files: &[FileStatus], actions: &[&str], skills: &[&str]) -> Value {
    let mut values = Vec::new();
    for skill in skills {
        let entries: Vec<Value> = files
            .iter()
            .zip(actions)
            .filter(|(file, _)| file.skill == *skill)
            .map(|(file, action)| {
                json!({
                    "path": file.path,
                    "action": action,
                    "digest": file.bundled_digest,
                })
            })
            .collect();
        values.push(json!({
            "skill": skill,
            "version": bundle_version(),
            "files": entries,
        }));
    }
    Value::Array(values)
}

/// Rewrite only managed files whose bundled digest differs from the recorded
/// one. An unmanaged file is never touched; a modified managed file refuses the
/// whole run unless `--force` is given.
fn update(
    project: &Path,
    selection: &Selection,
    manifest_state: ManifestState,
    force: bool,
) -> Result<Value, ErrorBody> {
    let Some(existing) = manifest_state.entries() else {
        return Err(ErrorBody::skill_unmanaged());
    };
    let roots = require_roots(
        managed_roots(selection, &manifest_state, project)?,
        Action::Update,
        &manifest_state,
    )?;
    let mut planned = Vec::new();
    for (root, _requested) in roots {
        let entry = existing
            .entry(root)
            .ok_or_else(ErrorBody::skill_unmanaged)?;
        for skill in SKILLS {
            if !entry.skills.contains_key(*skill) {
                return Err(ErrorBody::skill_unmanaged());
            }
        }
        let files = inspect_root(project, root, Some(entry))?;
        planned.push((root, files));
    }

    let conflicts: Vec<String> = planned
        .iter()
        .flat_map(|(_, files)| {
            files
                .iter()
                .filter(|file| file.state == "modified" && !force)
                .map(|file| file.path.clone())
        })
        .collect();
    if !conflicts.is_empty() {
        return Err(ErrorBody::skill_conflict(conflicts));
    }

    let mut manifest = existing.clone();
    let mut files_to_write = Vec::new();
    let mut updated = Vec::new();
    let mut unchanged = Vec::new();
    let mut unmanaged = Vec::new();
    let mut overwritten = Vec::new();
    let mut root_values = Vec::new();
    for (root, files) in &planned {
        let mut actions = Vec::new();
        for status in files {
            match status.state {
                "modified" | "unmanaged" if !force => {
                    if status.state == "unmanaged" {
                        unmanaged.push(status.path.clone());
                    }
                    actions.push("skipped");
                }
                _ => {
                    if let Some(action) = write_plan(status.state, force) {
                        files_to_write.push(UpdateFile {
                            path: status.path.clone(),
                            before: status.installed_digest.clone(),
                            contents: bundled_content(status.skill, status.file).to_owned(),
                        });
                        if action == "written" {
                            updated.push(status.path.clone());
                        } else {
                            overwritten.push(status.path.clone());
                        }
                        actions.push(action);
                    } else {
                        unchanged.push(status.path.clone());
                        actions.push("unchanged");
                    }
                }
            }
        }
        let index = manifest
            .roots
            .iter()
            .position(|candidate| candidate.root == *root)
            .ok_or_else(ErrorBody::skill_unmanaged)?;
        let hosts = manifest.roots[index].hosts.clone();
        let installed_at = manifest.roots[index].installed_at.clone();
        let mut skills = BTreeMap::new();
        for skill in SKILLS {
            let mut recorded_files = BTreeMap::new();
            for file in FILES {
                let status = files
                    .iter()
                    .find(|status| status.skill == *skill && status.file == *file)
                    .ok_or_else(write_failed)?;
                if status.state == "unmanaged" && !force {
                    continue;
                }
                recorded_files.insert((*file).to_owned(), status.bundled_digest.clone());
            }
            skills.insert(
                (*skill).to_owned(),
                SkillEntry {
                    version: bundle_version(),
                    files: recorded_files,
                },
            );
        }
        manifest.roots[index] = RootEntry {
            root: (*root).to_owned(),
            hosts,
            skills,
            installed_at,
        };
        root_values.push(json!({
            "root": root,
            "hosts": manifest.roots[index].hosts.clone(),
            "skills": skill_values_with_actions(files, &actions, SKILLS),
        }));
    }
    if files_to_write.is_empty() {
        save_manifest(project, &manifest)?;
    } else {
        let pending = PendingUpdate {
            version: UPDATE_RECORD_VERSION,
            before: sha256(&manifest_bytes(existing)?),
            manifest,
            files: files_to_write,
        };
        let path = update_path(project)?;
        let directory = path.parent().ok_or_else(invalid_project)?;
        let bytes = serde_json::to_vec(&pending).map_err(|_| write_failed())?;
        if bytes.len() as u64 > MAX_UPDATE_RECORD {
            return Err(write_failed());
        }
        atomic_write(&path, &bytes)?;
        crate::backup::sync_dir(directory).map_err(|_| write_failed())?;
        finish_update(project, &pending, atomic_write)?;
    }
    Ok(json!({
        "project": project.display().to_string(),
        "version": bundle_version(),
        "digest": bundle_digest(),
        "state": if updated.is_empty() && overwritten.is_empty() { "unchanged" } else { "updated" },
        "updated": updated,
        "unchanged": unchanged,
        "overwritten": overwritten,
        "unmanaged": unmanaged,
        "conflicts": Vec::<String>::new(),
        "roots": root_values,
    }))
}

/// Remove one directory only when it is empty. A missing directory or a
/// non-directory is left alone; a removal failure on a non-empty directory is
/// not an error.
fn remove_dir_if_empty(project: &Path, relative: &str) -> Result<(), ErrorBody> {
    let abs = safe_path(project, relative)?;
    match fs::symlink_metadata(&abs) {
        Ok(metadata) if metadata.is_dir() => {
            clean_temps(&abs);
            match fs::remove_dir(&abs) {
                Ok(()) => Ok(()),
                Err(_) => {
                    let non_empty = fs::read_dir(&abs)
                        .map(|mut entries| entries.next().is_some())
                        .unwrap_or(false);
                    if non_empty {
                        Ok(())
                    } else {
                        Err(write_failed())
                    }
                }
            }
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(write_failed()),
    }
}

/// Remove only files whose digest still matches the manifest. A modified or
/// unmanaged file is preserved and reported; the root directory itself stays.
fn uninstall(
    project: &Path,
    selection: &Selection,
    manifest_state: ManifestState,
) -> Result<Value, ErrorBody> {
    let Some(existing) = manifest_state.entries() else {
        return Err(ErrorBody::skill_unmanaged());
    };
    let roots = require_roots(
        managed_roots(selection, &manifest_state, project)?,
        Action::Uninstall,
        &manifest_state,
    )?;
    let mut manifest = existing.clone();
    let mut removed = Vec::new();
    let mut preserved: Vec<(String, &'static str)> = Vec::new();
    let mut root_values = Vec::new();
    for (root, requested) in roots {
        let index = manifest
            .roots
            .iter()
            .position(|candidate| candidate.root == root)
            .ok_or_else(ErrorBody::skill_unmanaged)?;
        let entry = manifest.roots[index].clone();
        let remaining: Vec<String> = entry
            .hosts
            .iter()
            .filter(|host| !requested.contains(host))
            .cloned()
            .collect();
        if !remaining.is_empty() {
            // Another host still discovers this root, so its files stay.
            manifest.roots[index].hosts = remaining.clone();
            root_values.push(json!({
                "root": root,
                "hosts": remaining,
                "state": "retained",
            }));
            continue;
        }
        for (skill, skill_entry) in &entry.skills {
            for (file, recorded) in &skill_entry.files {
                let relative = format!("{root}/{skill}/{file}");
                let abs = safe_path(project, &relative)?;
                match read_target(&abs)? {
                    None => removed.push(relative),
                    Some(bytes) => {
                        if sha256(&bytes) == *recorded {
                            fs::remove_file(&abs).map_err(|_| write_failed())?;
                            removed.push(relative);
                        } else {
                            preserved.push((relative, "modified"));
                        }
                    }
                }
            }
            remove_dir_if_empty(project, &format!("{root}/{skill}/agents"))?;
            remove_dir_if_empty(project, &format!("{root}/{skill}"))?;
        }
        // A target path that the manifest never owned is reported and left.
        for skill in SKILLS {
            for file in FILES {
                let owned = entry
                    .skills
                    .get(*skill)
                    .map(|entry| entry.files.contains_key(*file))
                    .unwrap_or(false);
                if owned {
                    continue;
                }
                let relative = format!("{root}/{skill}/{file}");
                let abs = safe_path(project, &relative)?;
                if read_target(&abs)?.is_some() {
                    preserved.push((relative, "unmanaged"));
                }
            }
        }
        manifest.roots.remove(index);
        root_values.push(json!({
            "root": root,
            "hosts": Vec::<String>::new(),
            "state": "removed",
        }));
    }
    if manifest.roots.is_empty() {
        remove_manifest(project)?;
    } else {
        save_manifest(project, &manifest)?;
    }
    Ok(json!({
        "project": project.display().to_string(),
        "state": if preserved.is_empty() { "uninstalled" } else { "partial" },
        "removed": removed,
        "preserved": preserved
            .into_iter()
            .map(|(path, reason)| json!({"path": path, "reason": reason}))
            .collect::<Vec<_>>(),
        "roots": root_values,
    }))
}

/// Validate every selected target before a mutating command creates any state.
/// This keeps a symlink or path escape from leaving `.postquay` behind.
fn preflight(
    project: &Path,
    selection: &Selection,
    manifest: &ManifestState,
    action: Action,
    force: bool,
) -> Result<(), ErrorBody> {
    let selected = match action {
        Action::Install => selected_roots(selection, manifest, project)?,
        _ => managed_roots(selection, manifest, project)?,
    };
    let roots = require_roots(selected, action, manifest)?;
    let mut conflicts = Vec::new();
    for (root, _) in roots {
        let entry = manifest.entries().and_then(|state| state.entry(root));
        if matches!(action, Action::Update | Action::Uninstall) {
            let entry = entry.ok_or_else(ErrorBody::skill_unmanaged)?;
            if action == Action::Update {
                for skill in SKILLS {
                    if !entry.skills.contains_key(*skill) {
                        return Err(ErrorBody::skill_unmanaged());
                    }
                }
            }
        }
        let files = inspect_root(project, root, entry)?;
        if force {
            continue;
        }
        match action {
            Action::Install => {
                for file in files {
                    if matches!(file.state, "modified" | "unmanaged") {
                        conflicts.push(file.path);
                    }
                }
            }
            Action::Update => {
                for file in files {
                    if file.state == "modified" {
                        conflicts.push(file.path);
                    }
                }
            }
            Action::Plan | Action::Uninstall => {}
        }
    }
    if conflicts.is_empty() {
        Ok(())
    } else {
        Err(ErrorBody::skill_conflict(conflicts))
    }
}

/// Run one `skills` command and return the envelope `data` value.
pub fn run(
    action: Action,
    host: Option<&str>,
    project: Option<&str>,
    force: bool,
) -> Result<Value, ErrorBody> {
    let project_root = canonical_project(project)?;
    let selection = selection(host)?;
    let manifest = load_manifest(&project_root)?;
    if action == Action::Plan {
        if pending_update(&project_root)?.is_some() {
            return Err(update_pending());
        }
        return plan(&project_root, &selection, &manifest);
    }
    // A refusal here leaves an untouched project untouched. Once another command
    // has begun to write, its files are not yet in the manifest: wait for it.
    if let Err(conflict) = preflight(&project_root, &selection, &manifest, action, force)
        && !project_root.join(MANIFEST_DIR).is_dir()
    {
        return Err(conflict);
    }
    let state_dir = ensure_state_dir(&project_root)?;
    let _lock = lock_manifest(&state_dir)?;
    if let Some(pending) = pending_update(&project_root)? {
        finish_update(&project_root, &pending, atomic_write)?;
    }
    let manifest = load_manifest(&project_root)?;
    preflight(&project_root, &selection, &manifest, action, force)?;
    match action {
        Action::Update => update(&project_root, &selection, manifest, force),
        Action::Uninstall => uninstall(&project_root, &selection, manifest),
        Action::Install | Action::Plan => install(&project_root, &selection, manifest, force),
    }
}

/// A bounded unified diff of the installed bytes against the bundled bytes.
/// Identical content yields `None`.
fn unified_diff(old: &[u8], new: &[u8], path: &str) -> Option<String> {
    let old = String::from_utf8_lossy(old);
    let new = String::from_utf8_lossy(new);
    if old == new {
        return None;
    }
    let left: Vec<&str> = old.split_inclusive('\n').collect();
    let right: Vec<&str> = new.split_inclusive('\n').collect();
    let mut out = String::new();
    out.push_str(&format!("--- a/{path}\n+++ b/{path}\n"));
    if left.len().saturating_mul(right.len()) > 4_000_000 {
        out.push_str(&format!(
            "@@ {} lines -> {} lines @@\n",
            left.len(),
            right.len()
        ));
        return Some(bound_diff(out));
    }
    // Longest common subsequence table.
    let mut table = vec![vec![0u32; right.len() + 1]; left.len() + 1];
    for i in (0..left.len()).rev() {
        for j in (0..right.len()).rev() {
            table[i][j] = if left[i] == right[j] {
                table[i + 1][j + 1] + 1
            } else {
                table[i + 1][j].max(table[i][j + 1])
            };
        }
    }
    #[derive(Clone, Copy)]
    enum Op {
        Equal(usize),
        Delete(usize),
        Insert(usize),
    }
    let mut ops = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < left.len() && j < right.len() {
        if left[i] == right[j] {
            ops.push(Op::Equal(i));
            i += 1;
            j += 1;
        } else if table[i + 1][j] >= table[i][j + 1] {
            ops.push(Op::Delete(i));
            i += 1;
        } else {
            ops.push(Op::Insert(j));
            j += 1;
        }
    }
    while i < left.len() {
        ops.push(Op::Delete(i));
        i += 1;
    }
    while j < right.len() {
        ops.push(Op::Insert(j));
        j += 1;
    }

    let context = 3usize;
    let mut hunks: Vec<(usize, usize)> = Vec::new();
    for (index, op) in ops.iter().enumerate() {
        if matches!(op, Op::Equal(..)) {
            continue;
        }
        let start = index.saturating_sub(context);
        let end = (index + context + 1).min(ops.len());
        match hunks.last_mut() {
            Some(last) if start <= last.1 => last.1 = end,
            _ => hunks.push((start, end)),
        }
    }
    for (start, end) in hunks {
        let old_before = ops[..start]
            .iter()
            .filter(|op| matches!(op, Op::Equal(..) | Op::Delete(..)))
            .count();
        let new_before = ops[..start]
            .iter()
            .filter(|op| matches!(op, Op::Equal(..) | Op::Insert(..)))
            .count();
        let old_count = ops[start..end]
            .iter()
            .filter(|op| matches!(op, Op::Equal(..) | Op::Delete(..)))
            .count();
        let new_count = ops[start..end]
            .iter()
            .filter(|op| matches!(op, Op::Equal(..) | Op::Insert(..)))
            .count();
        out.push_str(&format!(
            "@@ -{},{} +{},{} @@\n",
            old_before + 1,
            old_count,
            new_before + 1,
            new_count
        ));
        for op in &ops[start..end] {
            match *op {
                Op::Equal(index) => push_diff_line(&mut out, ' ', left[index]),
                Op::Delete(index) => push_diff_line(&mut out, '-', left[index]),
                Op::Insert(index) => push_diff_line(&mut out, '+', right[index]),
            }
        }
    }
    Some(bound_diff(out))
}

fn push_diff_line(out: &mut String, prefix: char, line: &str) {
    out.push(prefix);
    out.push_str(line);
    if !line.ends_with('\n') {
        out.push('\n');
    }
}

/// Cap a diff at `MAX_DIFF_BYTES`, marking a truncated tail.
fn bound_diff(mut text: String) -> String {
    if text.len() <= MAX_DIFF_BYTES {
        return text;
    }
    let marker = "... (truncated)\n";
    let keep = MAX_DIFF_BYTES.saturating_sub(marker.len());
    let mut end = keep.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut cut = text[..end].to_string();
    if let Some(position) = cut.rfind('\n') {
        cut.truncate(position + 1);
    }
    text = cut;
    text.push_str(marker);
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_host_map_matches_the_documented_roots() {
        assert_eq!(root_for("codex").unwrap(), ".agents/skills");
        assert_eq!(root_for("antigravity").unwrap(), ".agents/skills");
        assert_eq!(root_for("opencode").unwrap(), ".agents/skills");
        assert_eq!(root_for("claude-code").unwrap(), ".claude/skills");
        assert_eq!(root_for("grok").unwrap(), ".grok/skills");
        assert_eq!(root_for("omp").unwrap(), ".omp/skills");
        assert_eq!(root_for("pi").unwrap(), ".pi/skills");
        assert_eq!(root_for("cursor").unwrap_err().code, "unsupported_host");
        assert_eq!(
            hosts_for_root(".agents/skills").unwrap(),
            &["antigravity", "codex", "opencode"]
        );
        assert_eq!(hosts_for_root(".claude/skills").unwrap(), &["claude-code"]);
        assert_eq!(hosts_for_root(".omp/skills").unwrap(), &["omp"]);
    }

    #[test]
    fn the_bundle_version_is_the_package_version_plus_a_twelve_character_digest() {
        let digest = bundle_digest();
        assert_eq!(digest.len(), 64);
        assert!(digest.bytes().all(|byte| byte.is_ascii_hexdigit()));
        let version = bundle_version();
        assert!(version.starts_with(concat!(env!("CARGO_PKG_VERSION"), "+")));
        assert_eq!(version.len(), env!("CARGO_PKG_VERSION").len() + 1 + 12);
        assert_eq!(version, bundle_version());
        // Every bundled file carries its own digest in the concatenation.
        for (skill, file, content) in BUNDLED {
            assert_eq!(
                sha256(content.as_bytes()),
                sha256(bundled_content(skill, file).as_bytes())
            );
        }
    }

    #[test]
    fn a_partial_skill_update_is_recovered_before_a_later_uninstall() {
        for external_edit in [false, true] {
            let project = tempfile::tempdir().expect("synthetic project");
            let root = project.path().canonicalize().expect("project");
            let setting = root.to_str();
            run(Action::Install, Some("codex"), setting, false).unwrap();
            let previous = load_manifest(&root).unwrap();
            let previous = previous.entries().unwrap();
            let mut updated = previous.clone();
            let mut files = Vec::new();
            let project_root = ".agents/skills";
            let skill = "postquay";
            for file in FILES {
                let path = format!("{project_root}/{skill}/{file}");
                let bytes = fs::read(root.join(&path)).unwrap();
                let contents = format!("synthetic updated {file}\n");
                updated.roots[0]
                    .skills
                    .get_mut(skill)
                    .unwrap()
                    .files
                    .insert((*file).to_owned(), sha256(contents.as_bytes()));
                files.push(UpdateFile {
                    path,
                    before: Some(sha256(&bytes)),
                    contents,
                });
            }
            let pending = PendingUpdate {
                version: UPDATE_RECORD_VERSION,
                before: sha256(&manifest_bytes(previous).unwrap()),
                manifest: updated,
                files,
            };
            let intent = update_path(&root).unwrap();
            atomic_write(&intent, &serde_json::to_vec(&pending).unwrap()).unwrap();
            let second = root.join(&pending.files[1].path);
            let original_second = fs::read(&second).unwrap();
            assert!(
                finish_update(&root, &pending, |path, bytes| {
                    if path == second {
                        return Err(write_failed());
                    }
                    atomic_write(path, bytes)
                })
                .is_err()
            );
            assert!(intent.is_file());
            let first = root.join(&pending.files[0].path);
            assert_eq!(
                fs::read(&first).unwrap(),
                pending.files[0].contents.as_bytes()
            );
            assert_eq!(fs::read(&second).unwrap(), original_second);
            assert_eq!(
                fs::read(manifest_path(&root).unwrap()).unwrap(),
                manifest_bytes(previous).unwrap()
            );
            assert_eq!(
                run(Action::Plan, Some("codex"), setting, false)
                    .unwrap_err()
                    .code,
                "write_failed"
            );
            if external_edit {
                fs::write(&second, b"synthetic user edit").unwrap();
                assert_eq!(
                    run(Action::Uninstall, Some("codex"), setting, false)
                        .unwrap_err()
                        .code,
                    "skill_conflict"
                );
                assert_eq!(fs::read(&second).unwrap(), b"synthetic user edit");
                assert!(intent.is_file());
                fs::write(&second, &original_second).unwrap();
            }
            run(Action::Uninstall, Some("codex"), setting, false).unwrap();
            assert!(!intent.exists());
            assert!(!first.exists());
            assert!(!second.exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_update_records_its_intent_before_replacing_the_first_file() {
        use std::os::unix::fs::PermissionsExt;

        let folder = tempfile::tempdir().expect("synthetic project");
        let root = folder.path().canonicalize().unwrap();
        let setting = root.to_str();
        run(Action::Install, Some("codex"), setting, false).unwrap();
        let mut older = load_manifest(&root).unwrap().entries().unwrap().clone();
        let skill_root = root.join(".agents/skills/postquay");
        for file in FILES {
            let contents = b"synthetic previous version\n";
            fs::write(skill_root.join(file), contents).unwrap();
            older.roots[0]
                .skills
                .get_mut("postquay")
                .unwrap()
                .files
                .insert((*file).to_owned(), sha256(contents));
        }
        save_manifest(&root, &older).unwrap();

        let locked = skill_root.join("agents");
        let permissions = locked.metadata().unwrap().permissions();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
        let probe = locked.join("probe");
        if fs::write(&probe, b"").is_ok() {
            // This fixture requires a process that cannot bypass file permissions.
            fs::set_permissions(&locked, permissions).unwrap();
            return;
        }
        let first = run(Action::Update, Some("codex"), setting, false);
        fs::set_permissions(&locked, permissions).unwrap();
        assert_eq!(first.unwrap_err().code, "write_failed");
        assert!(update_path(&root).unwrap().is_file());
        assert_eq!(
            fs::read(skill_root.join("SKILL.md")).unwrap(),
            bundled_content("postquay", "SKILL.md").as_bytes(),
        );
        run(Action::Update, Some("codex"), setting, false).unwrap();
        assert!(!update_path(&root).unwrap().exists());
        assert_eq!(
            fs::read(locked.join("openai.yaml")).unwrap(),
            bundled_content("postquay", "agents/openai.yaml").as_bytes(),
        );
    }

    #[test]
    fn a_unified_diff_shows_context_and_both_sides() {
        let diff = unified_diff(
            b"one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\n",
            b"one\ntwo\nthree\nFOUR\nfive\nsix\nseven\neight\n",
            ".agents/skills/postquay/SKILL.md",
        )
        .expect("changed content has a diff");
        assert!(diff.starts_with("--- a/.agents/skills/postquay/SKILL.md\n"));
        assert!(diff.contains("+++ b/.agents/skills/postquay/SKILL.md\n"));
        assert!(diff.contains("-four\n"));
        assert!(diff.contains("+FOUR\n"));
        assert!(diff.contains(" two\n"));
        assert_eq!(
            unified_diff(b"same\n", b"same\n", "SKILL.md"),
            None,
            "identical content has no diff"
        );
    }

    #[test]
    fn a_diff_is_bounded_and_marked_when_truncated() {
        let old = "x".repeat(MAX_DIFF_BYTES * 2);
        let new = "y".repeat(MAX_DIFF_BYTES * 2);
        let diff = unified_diff(old.as_bytes(), new.as_bytes(), "SKILL.md").expect("diff");
        assert!(diff.len() <= MAX_DIFF_BYTES);
        assert!(diff.ends_with("... (truncated)\n"));
    }

    #[test]
    fn a_manifest_round_trips_with_sorted_roots_and_hosts() {
        let manifest = Manifest {
            version: MANIFEST_VERSION,
            roots: vec![
                installed_entry(".omp/skills", &["omp".into()], "t1".into()),
                installed_entry(
                    ".agents/skills",
                    &["opencode".into(), "codex".into(), "antigravity".into()],
                    "t0".into(),
                ),
            ],
        };
        let bytes = serde_json::to_vec_pretty(&manifest).unwrap();
        let parsed: Manifest = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(parsed.version, MANIFEST_VERSION);
        assert_eq!(parsed.roots.len(), 2);
        let agents = parsed.entry(".agents/skills").expect("agents entry");
        assert_eq!(agents.hosts.len(), 3);
        let skill = agents.skills.get("postquay").expect("postquay skill");
        assert_eq!(skill.files.len(), 2);
        assert_eq!(
            skill.files.get("SKILL.md").unwrap(),
            &sha256(bundled_content("postquay", "SKILL.md").as_bytes())
        );
    }
}
