//! Per-UART dictionary changes, optionally armed by a raw console-line regex.
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use regex::Regex;
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use crate::config::models::ParserConfig;
use crate::parsers::{try_create_dictionary_parser, validate_dictionary, StreamParser};
use crate::session::manager::atomic_write_file;
use crate::session::SessionManager;
use crate::sources::line_scan::{LineScan, Scanned};

pub const MAX_DICTIONARY_BYTES: usize = 8 * 1024 * 1024;
const MAX_STAGED_BYTES: usize = 64 * 1024 * 1024;
const APPLY_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_ANCHOR_LINE: usize = 16 * 1024;
/// The parser identity matching uses; Back to Auto restores it.
const AUTO_PARSER_TYPE: &str = "zephyr-dict";
const ANCHOR_LINE_TIMEOUT: Duration = Duration::from_secs(60);
/// A half-seen line is handed to the parser once the UART has been quiet this long: its last
/// bytes may be the tail of a record, and the parser gives up on a stalled record after 5 s.
/// shortcut: a marker split by a pause this long is missed, fine for firmware that writes it whole.
const ANCHOR_IDLE_FLUSH: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, Serialize)]
pub struct ArmedStatus {
    pub dictionary_id: String,
    pub activate_on_regex: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DictionaryInfo {
    pub dictionary_id: String,
    pub build_id: Option<serde_json::Value>,
    /// The firmware identity this dictionary stores in `identity.db_field`, if configured.
    pub identity: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ConfiguredDictionary {
    pub path: String,
    pub dictionary: Option<DictionaryInfo>,
    pub error: Option<String>,
    /// The file differs from the snapshot taken at startup or at the last reload
    /// (for example after a firmware rebuild). Computed on every status read.
    pub changed_on_disk: bool,
    /// This entry carries the last identity the device sent. Computed on every status read.
    pub matches_device: bool,
    /// The file now holds another build. This entry is kept for the dictionary it was, which the
    /// device may still run; the new build is a separate entry.
    pub superseded: bool,
    /// When the file was last modified (RFC 3339): the build time of a rebuilt
    /// dictionary. Computed on every status read from the file's snapshot stamp.
    pub built_at: Option<String>,
    #[serde(skip)]
    stamp: Option<FileStamp>,
}

/// Set when `parser.database` is a folder.
#[derive(Clone, Debug, Serialize)]
pub struct DiscoveryStatus {
    pub folder: String,
}

/// The last identity line the device sent and what was made of it.
#[derive(Clone, Debug, Default, Serialize)]
pub struct IdentityStatus {
    pub last_seen: Option<String>,
    /// The catalog dictionary that carries `last_seen`; `None` when nothing (or more than one) does.
    pub matched_dictionary_id: Option<String>,
    /// The generation when the line was seen.
    pub generation: Option<u64>,
    pub at: Option<String>,
}

/// `parser.identity` as the RX owner and the control plane use it.
#[derive(Clone, Debug)]
struct IdentityMatcher {
    regex: Regex,
    db_field: String,
}

impl DictionaryStatus {
    /// The recorded choice wins while it still holds the active dictionary
    /// (the active one can also change out of band, for example by a raw-line
    /// anchor); otherwise the first entry with the active id.
    fn resolved_active_index(&self) -> Option<usize> {
        let id = &self.dictionary.as_ref()?.dictionary_id;
        let holds = |i: usize| {
            self.configured[i]
                .dictionary
                .as_ref()
                .map(|d| &d.dictionary_id)
                == Some(id)
        };
        self.active_index
            .filter(|&i| i < self.configured.len() && holds(i))
            .or_else(|| (0..self.configured.len()).find(|&i| holds(i)))
    }
}

/// Cheap change detector for a dictionary file: modification time and size.
type FileStamp = (std::time::SystemTime, u64);

fn file_stamp(path: &str) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

#[derive(Clone, Debug, Serialize)]
pub struct DictionaryStatus {
    pub source_id: String,
    pub generation: u64,
    pub parser_type: String,
    pub dictionary: Option<DictionaryInfo>,
    pub raw_file: Option<String>,
    pub raw_offset: u64,
    pub raw_error: Option<String>,
    pub configured: Vec<ConfiguredDictionary>,
    /// The configured entry the active dictionary comes from. Two files with the
    /// same bytes share a `dictionary_id`, so the entry is tracked on its own:
    /// Reload and `parser.watch` follow this file, not "the first with this id".
    pub active_index: Option<usize>,
    pub armed: Option<ArmedStatus>,
    pub discovery: Option<DiscoveryStatus>,
    /// `auto` (the identity the device sends decides) or `pinned`; `None` without `parser.identity`.
    pub selection: Option<&'static str>,
    pub identity: Option<IdentityStatus>,
    /// `parser.watch`: the active file is reloaded automatically when it changes.
    pub watch: bool,
    /// Why the last automatic reload failed; cleared by the next success.
    pub watch_error: Option<String>,
}

/// Result of re-reading the active configured dictionary file.
#[derive(Clone, Debug, Serialize)]
pub struct ReloadOutcome {
    /// `false` when the file is byte-identical to the active dictionary.
    pub reloaded: bool,
    pub path: String,
    pub dictionary: DictionaryInfo,
    pub status: DictionaryStatus,
}

fn read_dictionary_file(path: &str) -> Result<String, String> {
    let mut json = String::new();
    File::open(path)
        .map_err(|e| e.to_string())?
        .take((MAX_DICTIONARY_BYTES + 1) as u64)
        .read_to_string(&mut json)
        .map_err(|e| e.to_string())?;
    Ok(json)
}

type ActivationResult = (
    Result<DictionaryStatus, String>,
    oneshot::Sender<Result<DictionaryStatus, String>>,
    Vec<String>,
);

/// Why a dictionary is staged. Only `Catalog` entries are dropped from memory when the device
/// moves on; their snapshot file stays in the session, so they can be loaded again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Origin {
    /// Loaded on demand for a folder entry.
    Catalog,
    /// A configured file or list entry.
    Configured,
    /// Uploaded with `dictionary.stage`.
    Upload,
}

struct Staged {
    info: DictionaryInfo,
    json: Arc<str>,
    origin: Origin,
}

struct Update {
    config: ParserConfig,
    parser: Box<dyn StreamParser>,
    info: DictionaryInfo,
    expected_generation: u64,
    arm: Option<Regex>,
    deadline: Instant,
    ack: oneshot::Sender<Result<DictionaryStatus, String>>,
}

struct Armed {
    config: ParserConfig,
    // UartSource is shared during reconnect; the RX owner alone takes this parser.
    parser: Mutex<Box<dyn StreamParser>>,
    info: DictionaryInfo,
    regex: Regex,
}

/// Cloneable control-plane handle; the RX owner alone applies updates.
#[derive(Clone)]
pub struct DictionaryControl {
    updates: mpsc::Sender<Update>,
    staged: Arc<Mutex<HashMap<String, Staged>>>,
    status: Arc<Mutex<DictionaryStatus>>,
    session: Arc<Mutex<SessionManager>>,
    artifact_name: String,
    capture_raw: Arc<AtomicBool>,
    identity: Option<IdentityMatcher>,
    /// `parser.database` was a folder: it is looked at again for new and rebuilt dictionaries.
    folder: Option<PathBuf>,
    /// The configured file or list, looked at again when the device runs a build nobody carries.
    files: Vec<String>,
    /// The selection is `auto`: the RX owner matches identity lines.
    auto: Arc<AtomicBool>,
    /// `parser.raw_capture`: a parser created at runtime keeps writing capture lines.
    parser_raw_capture: bool,
}

pub struct DictionaryRuntime {
    control: DictionaryControl,
    updates: mpsc::Receiver<Update>,
    raw: Option<(PathBuf, File)>,
    armed: Option<Armed>,
    /// Raw console lines seen so far; only used while a matcher is armed.
    scan: LineScan,
}

impl DictionaryControl {
    pub fn new(
        source: &str,
        config: &ParserConfig,
        session: Arc<Mutex<SessionManager>>,
    ) -> Result<(Self, DictionaryRuntime), String> {
        let (tx, rx) = mpsc::channel(8);
        let identity = config
            .identity
            .as_ref()
            .map(|identity| {
                let regex = Regex::new(&identity.line_regex)
                    .map_err(|e| format!("invalid parser.identity.line_regex: {e}"))?;
                if regex.captures_len() < 2 || regex.is_match("") {
                    return Err("parser.identity.line_regex needs a capture group and must not match an empty line".to_string());
                }
                Ok(IdentityMatcher {
                    regex,
                    db_field: identity.db_field.clone(),
                })
            })
            .transpose()?;
        let control = Self {
            updates: tx,
            staged: Arc::new(Mutex::new(HashMap::new())),
            status: Arc::new(Mutex::new(DictionaryStatus {
                source_id: source.into(),
                generation: 0,
                parser_type: config.parser_type.clone(),
                dictionary: None,
                raw_file: None,
                raw_offset: 0,
                raw_error: None,
                configured: Vec::new(),
                active_index: None,
                armed: None,
                discovery: config
                    .database_folder
                    .clone()
                    .map(|folder| DiscoveryStatus { folder }),
                selection: config.identity.as_ref().map(|_| "auto"),
                identity: config.identity.as_ref().map(|_| IdentityStatus::default()),
                watch: config.watch,
                watch_error: None,
            })),
            session,
            artifact_name: format!("{:x}", Sha256::digest(source.as_bytes())),
            // The history of an identity switch records a raw offset, so Auto captures from the start.
            capture_raw: Arc::new(AtomicBool::new(identity.is_some())),
            auto: Arc::new(AtomicBool::new(identity.is_some())),
            identity,
            folder: config.database_folder.clone().map(PathBuf::from),
            files: config
                .database
                .as_ref()
                .map(|d| d.paths().to_vec())
                .unwrap_or_default(),
            parser_raw_capture: config.raw_capture,
        };
        if matches!(
            config.parser_type.as_str(),
            "zephyr-dict" | "zephyr-dict-hex"
        ) {
            let paths = config
                .database
                .as_ref()
                .ok_or("dictionary path is missing")?
                .paths();
            if paths.is_empty() {
                return Err("dictionary path list is empty".into());
            }
            let folder = config.database_folder.is_some();
            let rows = paths
                .iter()
                .map(|path| {
                    // Stamp first: a write that lands after the read must show as changed.
                    let stamp = file_stamp(path);
                    // A folder may hold hundreds of builds: they are listed, and loaded when needed.
                    let described = read_dictionary_file(path).and_then(|json| {
                        if folder {
                            control.describe(&json)
                        } else {
                            control.stage_bytes(&json, Origin::Configured)
                        }
                    });
                    ConfiguredDictionary {
                        path: path.clone(),
                        dictionary: described.as_ref().ok().cloned(),
                        error: described.err(),
                        changed_on_disk: false,
                        matches_device: false,
                        superseded: false,
                        built_at: None,
                        stamp,
                    }
                })
                .collect::<Vec<_>>();
            control.status.lock().unwrap().configured = rows;
            // A configured file or list keeps its first entry mandatory. A folder may hold broken
            // files: the first one that loads is active.
            let rows = control.status.lock().unwrap().configured.clone();
            let mut first_error = None;
            for (index, row) in rows.iter().enumerate() {
                let loaded = match (&row.dictionary, &row.error) {
                    (Some(info), _) if folder => control.ensure_staged(&info.dictionary_id),
                    (Some(_), _) => Ok(()),
                    (None, error) => Err(error.clone().unwrap_or_default()),
                };
                match loaded {
                    Ok(()) => {
                        let mut status = control.status.lock().unwrap();
                        status.dictionary = row.dictionary.clone();
                        status.active_index = Some(index);
                        break;
                    }
                    Err(e) if !folder => return Err(e),
                    Err(e) => {
                        first_error.get_or_insert(e);
                    }
                }
            }
            // A folder that follows the firmware may start empty-handed: a repaired file is found
            // by the rescan, and the device's identity line picks it.
            let follows_device = folder && control.identity.is_some();
            if control.status.lock().unwrap().dictionary.is_none() && !follows_device {
                return Err(first_error.unwrap_or_else(|| "no usable dictionary".into()));
            }
        }
        let runtime = DictionaryRuntime {
            control: control.clone(),
            updates: rx,
            raw: None,
            armed: None,
            scan: LineScan::default(),
        };
        Ok((control, runtime))
    }

    /// Look at the folder (or, for a file or a list, the configured files) again: list new files, re-read files that changed, and keep what the
    /// device may still run. Returns whether the catalog changed. Files are only read when their
    /// modification time or size changed, so an idle scan costs a directory walk.
    ///
    /// A file that now holds another build keeps its old entry as `superseded` when that build was
    /// ever loaded (its snapshot is in the session), and the new build is a new entry. An entry
    /// that was never loaded is replaced or dropped: nothing of it is left to keep.
    pub fn rescan(&self) -> Result<bool, String> {
        self.rescan_settled(Duration::ZERO)
    }

    /// Like `rescan`, but a file modified less than `settle` ago is left for the next scan: it may
    /// still be being written. The scan on the receive path does not wait, since a device that
    /// runs a build is long past its writing.
    pub fn rescan_settled(&self, settle: Duration) -> Result<bool, String> {
        let found = match &self.folder {
            Some(folder) => crate::config::paths::discover_dictionaries(folder)?,
            // A deleted file is `gone`, like in a folder: its old build stays if it was loaded.
            None => self
                .files
                .iter()
                .filter(|p| file_stamp(p).is_some())
                .cloned()
                .collect(),
        };
        let rows: Vec<(String, Option<FileStamp>, bool)> = self
            .status
            .lock()
            .unwrap()
            .configured
            .iter()
            .map(|c| (c.path.clone(), c.stamp, c.superseded))
            .collect();
        let live = |path: &str| {
            rows.iter()
                .find(|(p, _, superseded)| p == path && !superseded)
        };
        // Read outside the lock: a build is a few MiB.
        let mut fresh: Vec<(String, Option<FileStamp>, Result<DictionaryInfo, String>)> =
            Vec::new();
        for path in &found {
            let stamp = file_stamp(path);
            if live(path).is_some_and(|(_, known, _)| *known == stamp) {
                continue;
            }
            if stamp.is_some_and(|(modified, _)| modified.elapsed().is_ok_and(|age| age < settle)) {
                continue; // still being written
            }
            fresh.push((
                path.clone(),
                stamp,
                read_dictionary_file(path).and_then(|json| self.describe(&json)),
            ));
        }
        let gone: Vec<&String> = rows
            .iter()
            .filter(|(p, _, superseded)| !superseded && !found.contains(p))
            .map(|(p, _, _)| p)
            .collect();
        if fresh.is_empty() && gone.is_empty() {
            return Ok(false);
        }

        let kept = |id: &str| self.directory().join(format!("{id}.json")).exists();
        let mut guard = self.status.lock().unwrap();
        let status = &mut *guard;
        let active = status.active_index;
        let mut list: Vec<(ConfiguredDictionary, bool)> = std::mem::take(&mut status.configured)
            .into_iter()
            .enumerate()
            .map(|(i, row)| (row, Some(i) == active))
            .collect();
        let supersede = |list: &mut Vec<(ConfiguredDictionary, bool)>, path: &str| {
            if let Some(at) = list
                .iter()
                .position(|(r, _)| r.path == path && !r.superseded)
            {
                let keeps = list[at]
                    .0
                    .dictionary
                    .as_ref()
                    .is_some_and(|d| kept(&d.dictionary_id));
                if keeps {
                    list[at].0.superseded = true;
                } else {
                    list.remove(at);
                }
            }
        };
        for path in gone {
            supersede(&mut list, path);
        }
        for (path, stamp, described) in fresh {
            let same = described.as_ref().ok().and_then(|new| {
                list.iter()
                    .find(|(r, _)| r.path == path && !r.superseded)
                    .filter(|(r, _)| {
                        r.dictionary.as_ref().map(|d| &d.dictionary_id) == Some(&new.dictionary_id)
                    })
            });
            if same.is_some() {
                // A touched file: the same build, a new stamp.
                if let Some((row, _)) = list
                    .iter_mut()
                    .find(|(r, _)| r.path == path && !r.superseded)
                {
                    row.stamp = stamp;
                }
                continue;
            }
            supersede(&mut list, &path);
            list.push((
                ConfiguredDictionary {
                    path,
                    dictionary: described.as_ref().ok().cloned(),
                    error: described.err(),
                    changed_on_disk: false,
                    matches_device: false,
                    superseded: false,
                    built_at: None,
                    stamp,
                },
                false,
            ));
        }
        // Newest build first, old builds kept for the device last. The sort is stable.
        list.sort_by_key(|(r, _)| {
            (
                r.superseded,
                std::cmp::Reverse(r.stamp.map(|(modified, _)| modified)),
            )
        });
        status.active_index = list.iter().position(|(_, is_active)| *is_active);
        status.configured = list.into_iter().map(|(row, _)| row).collect();
        drop(guard);
        self.evict_stale();
        Ok(true)
    }

    /// Scan the folder in the background so that a new build is in the catalog (and in the
    /// selector) before the device runs it. Ends when the UART source stops.
    pub async fn rescan_folder_loop(self) {
        const POLL: Duration = Duration::from_secs(3);
        loop {
            tokio::time::sleep(POLL).await;
            if self.updates.is_closed() {
                return;
            }
            let control = self.clone();
            // A file written a moment ago may be half there: it waits for the next scan.
            let scan = move || control.rescan_settled(Duration::from_secs(1));
            if let Ok(Err(e)) = tokio::task::spawn_blocking(scan).await {
                tracing::debug!(
                    "[{}] dictionary folder scan failed: {e}",
                    self.status().source_id
                );
            }
        }
    }

    /// The distinct dictionaries of the catalog that carry `identity`: what is staged (uploads and
    /// the loaded ones) and what a folder listed. One id is one content, so identical files are one.
    fn carriers(&self, identity: &str) -> Vec<String> {
        // One lock at a time: `status` and `staged` are never held together (reload takes them in
        // the other order), so the receive path cannot deadlock with a control request.
        let mut ids: Vec<String> = self
            .staged
            .lock()
            .unwrap()
            .values()
            .filter(|s| s.info.identity.as_deref() == Some(identity))
            .map(|s| s.info.dictionary_id.clone())
            .collect();
        let listed: Vec<String> = self
            .status
            .lock()
            .unwrap()
            .configured
            .iter()
            .filter_map(|c| c.dictionary.as_ref())
            .filter(|d| d.identity.as_deref() == Some(identity))
            .map(|d| d.dictionary_id.clone())
            .collect();
        ids.extend(listed);
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    /// Remember the identity the device sent and the catalog dictionary that carries it.
    fn record_identity(&self, token: &str, matched: Option<&str>) {
        let mut status = self.status.lock().unwrap();
        let generation = status.generation;
        status.identity = Some(IdentityStatus {
            last_seen: Some(token.to_string()),
            matched_dictionary_id: matched.map(str::to_string),
            generation: Some(generation),
            at: Some(chrono::Local::now().to_rfc3339()),
        });
    }

    fn directory(&self) -> PathBuf {
        self.session
            .lock()
            .unwrap()
            .session_dir()
            .join("dictionaries")
    }

    /// The RX owner is gone. Sources that cannot switch dictionaries at runtime
    /// (anything but UART) drop their runtime straight away.
    pub fn is_closed(&self) -> bool {
        self.updates.is_closed()
    }

    pub fn status(&self) -> DictionaryStatus {
        let mut status = self.status.lock().unwrap().clone();
        status.active_index = status.resolved_active_index();
        let seen = status.identity.as_ref().and_then(|i| i.last_seen.clone());
        for item in &mut status.configured {
            item.matches_device = seen.is_some()
                && item.dictionary.as_ref().and_then(|d| d.identity.as_ref()) == seen.as_ref();
            // A superseded entry is an old build kept on purpose, not a file to reload.
            item.changed_on_disk = !item.superseded
                && item.dictionary.is_some()
                && file_stamp(&item.path) != item.stamp;
            item.built_at = item.stamp.map(|(modified, _)| {
                chrono::DateTime::<chrono::Local>::from(modified).to_rfc3339()
            });
        }
        status
    }

    /// Upload exact UTF-8 JSON bytes, not an arbitrary server-side file path.
    /// SHA256 binds the snapshot to the actual artifact, not a branch name.
    pub fn stage(&self, json: &str) -> Result<DictionaryInfo, String> {
        let info = self.stage_bytes(json, Origin::Upload)?;
        self.capture_raw.store(true, Ordering::Release);
        Ok(info)
    }

    /// Arm only after the RX owner acknowledges the raw-line matcher.
    pub async fn stage_with_regex(
        &self,
        json: &str,
        activate_on_regex: Option<&str>,
    ) -> Result<DictionaryInfo, String> {
        let Some(pattern) = activate_on_regex else {
            return self.stage(json);
        };
        if pattern.chars().count() > 1024 {
            return Err("activate_on_regex exceeds 1024 characters".into());
        }
        let regex = Regex::new(pattern).map_err(|e| format!("invalid activate_on_regex: {e}"))?;
        if regex.is_match("") {
            return Err("activate_on_regex must not match an empty line".into());
        }
        let status = self.status();
        if status.parser_type != "zephyr-dict" {
            return Err("activate_on_regex requires zephyr-dict parser".into());
        }
        let info = self.stage(json)?;
        if status.dictionary.as_ref() == Some(&info) {
            return Err("dictionary is already active".into());
        }
        self.queue_update(
            &info.dictionary_id,
            "zephyr-dict",
            status.generation,
            Some(regex),
        )
        .await?;
        Ok(info)
    }

    /// Add a dictionary to this source's catalog without activating it. With `parser.identity`,
    /// the catalog is what Auto matches the device's identity line against. `identity` names the
    /// identity of a dictionary that has no `db_field`; it must agree with the field if there is one,
    /// and no other dictionary may carry the same identity.
    pub fn stage_catalog(
        &self,
        json: &str,
        identity: Option<&str>,
    ) -> Result<DictionaryInfo, String> {
        if let Some(given) = identity {
            if self.identity.is_none() {
                return Err("parser.identity is not configured for this source".into());
            }
            if given.is_empty() || given.chars().count() > 1024 {
                return Err("identity must be 1 to 1024 characters".into());
            }
        }
        let id = format!("{:x}", Sha256::digest(json.as_bytes()));
        let existed = self.staged.lock().unwrap().contains_key(&id);
        let mut info = self.stage(json)?;
        let candidate = match (info.identity.as_deref(), identity) {
            (Some(field), Some(given)) if field != given => {
                self.unstage_new(&id, existed);
                return Err(format!(
                    "identity differs from the dictionary's own ({field})"
                ));
            }
            (Some(field), _) => Some(field.to_string()),
            (None, given) => given.map(str::to_string),
        };
        if let Some(candidate) = &candidate {
            let other = self
                .staged
                .lock()
                .unwrap()
                .values()
                .find(|s| {
                    s.info.dictionary_id != id && s.info.identity.as_deref() == Some(candidate)
                })
                .map(|s| s.info.dictionary_id.clone());
            if let Some(other) = other {
                self.unstage_new(&id, existed);
                return Err(format!(
                    "identity is already carried by dictionary {}",
                    &other[..other.len().min(12)]
                ));
            }
            if info.identity.is_none() {
                self.set_identity(&id, candidate);
                info.identity = Some(candidate.clone());
            }
        }
        Ok(info)
    }

    fn unstage_new(&self, id: &str, existed: bool) {
        if !existed {
            self.staged.lock().unwrap().remove(id);
        }
    }

    /// Give a staged dictionary the identity it was uploaded with, everywhere its info is kept.
    fn set_identity(&self, id: &str, identity: &str) {
        if let Some(staged) = self.staged.lock().unwrap().get_mut(id) {
            staged.info.identity = Some(identity.to_string());
        }
        let mut guard = self.status.lock().unwrap();
        let status = &mut *guard;
        let known = status
            .dictionary
            .iter_mut()
            .chain(
                status
                    .configured
                    .iter_mut()
                    .filter_map(|c| c.dictionary.as_mut()),
            )
            .filter(|d| d.dictionary_id == id);
        for info in known {
            info.identity = Some(identity.to_string());
        }
    }

    /// Validate a dictionary and describe it. Nothing is stored.
    fn describe(&self, json: &str) -> Result<DictionaryInfo, String> {
        if json.len() > MAX_DICTIONARY_BYTES {
            return Err("dictionary exceeds 8 MiB".into());
        }
        validate_dictionary(json)?;
        let value = serde_json::from_str::<serde_json::Value>(json).map_err(|e| e.to_string())?;
        Ok(DictionaryInfo {
            dictionary_id: format!("{:x}", Sha256::digest(json.as_bytes())),
            build_id: value.get("build_id").cloned(),
            identity: self
                .identity
                .as_ref()
                .and_then(|matcher| value.get(&matcher.db_field))
                .and_then(|identity| identity.as_str())
                .map(str::to_string),
        })
    }

    fn stage_bytes(&self, json: &str, origin: Origin) -> Result<DictionaryInfo, String> {
        let info = self.describe(json)?;
        let mut staged = self.staged.lock().unwrap();
        if let Some(known) = staged.get_mut(&info.dictionary_id) {
            known.origin = known.origin.max(origin); // an upload must not be dropped as a catalog entry
            return Ok(info);
        }
        if staged.values().map(|s| s.json.len()).sum::<usize>() + json.len() > MAX_STAGED_BYTES {
            return Err("staged dictionaries exceed 64 MiB per source".into());
        }
        let dir = self.directory();
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        atomic_write_file(
            &dir.join(format!("{}.json", info.dictionary_id)),
            json.as_bytes(),
        )
        .map_err(|e| e.to_string())?;
        staged.insert(
            info.dictionary_id.clone(),
            Staged {
                info: info.clone(),
                json: json.into(),
                origin,
            },
        );
        Ok(info)
    }

    /// Load a catalog dictionary that is not in memory: from the snapshot of an earlier use, else
    /// from the file it was indexed from, as long as that file still holds the same bytes.
    fn ensure_staged(&self, dictionary_id: &str) -> Result<(), String> {
        if self.staged.lock().unwrap().contains_key(dictionary_id) {
            return Ok(());
        }
        let same =
            |json: &String| format!("{:x}", Sha256::digest(json.as_bytes())) == dictionary_id;
        let snapshot = self.directory().join(format!("{dictionary_id}.json"));
        let from_snapshot = read_dictionary_file(&snapshot.to_string_lossy())
            .ok()
            .filter(same);
        let paths: Vec<String> = self
            .status
            .lock()
            .unwrap()
            .configured
            .iter()
            .filter(|c| {
                c.dictionary.as_ref().map(|d| d.dictionary_id.as_str()) == Some(dictionary_id)
            })
            .map(|c| c.path.clone())
            .collect();
        let json = from_snapshot
            .or_else(|| paths.iter().find_map(|path| read_dictionary_file(path).ok().filter(same)))
            .ok_or("the dictionary file changed or is gone since it was listed; wait for the next scan")?;
        self.stage_bytes(&json, Origin::Catalog).map(|_| ())
    }

    /// Free configured dictionaries that only an old build (a superseded entry) still names: their
    /// snapshot file stays, and `ensure_staged` loads it again when the device runs that build.
    fn evict_stale(&self) {
        let (live, active) = {
            let status = self.status.lock().unwrap();
            let live: std::collections::HashSet<String> = status
                .configured
                .iter()
                .filter(|c| !c.superseded)
                .filter_map(|c| c.dictionary.as_ref().map(|d| d.dictionary_id.clone()))
                .collect();
            (
                live,
                status.dictionary.as_ref().map(|d| d.dictionary_id.clone()),
            )
        };
        self.staged.lock().unwrap().retain(|id, s| {
            s.origin != Origin::Configured || live.contains(id) || active.as_deref() == Some(id)
        });
    }

    /// The device moved on: free the catalog dictionaries that are no longer in use. Their
    /// snapshot files stay, so a later identity can load them again.
    fn evict_catalog(&self, keep: &str) {
        self.staged
            .lock()
            .unwrap()
            .retain(|id, s| s.origin != Origin::Catalog || id == keep);
    }

    /// Follow the device again: the identity it sends decides. The last identity seen is looked up
    /// in the catalog as it is now: one dictionary carries it and it is not the active one, switch
    /// to it; none or more than one, keep the active dictionary.
    pub async fn auto(&self, expected_generation: u64) -> Result<DictionaryStatus, String> {
        if self.identity.is_none() {
            return Err("parser.identity is not configured for this source".into());
        }
        let status = self.status();
        if status.generation != expected_generation {
            return Err(format!(
                "generation conflict: active generation is {}",
                status.generation
            ));
        }
        // Identity matching decodes binary records; a hand-picked HEX parser must not outlive Auto.
        let wrong_parser = status.parser_type != AUTO_PARSER_TYPE;
        let last_seen = status.identity.as_ref().and_then(|i| i.last_seen.clone());
        let Some(last_seen) = last_seen else {
            if wrong_parser {
                if let Some(active) = status.dictionary.as_ref() {
                    self.queue_update(
                        &active.dictionary_id,
                        AUTO_PARSER_TYPE,
                        expected_generation,
                        None,
                    )
                    .await?;
                }
            }
            self.set_selection(true);
            return Ok(self.status());
        };
        let mut ids = self.carriers(&last_seen);
        if ids.is_empty() {
            let control = self.clone();
            let _ = tokio::task::spawn_blocking(move || control.rescan()).await;
            ids = self.carriers(&last_seen);
        }
        let status = self.status();
        match ids.as_slice() {
            [id] => {
                let active = status.dictionary.as_ref().map(|d| d.dictionary_id.as_str());
                if active != Some(id.as_str()) || wrong_parser {
                    let index = status.configured.iter().position(|c| {
                        c.dictionary.as_ref().map(|d| d.dictionary_id.as_str()) == Some(id.as_str())
                    });
                    self.queue_update(id, AUTO_PARSER_TYPE, expected_generation, None)
                        .await?;
                    if index.is_some() {
                        self.status.lock().unwrap().active_index = index;
                    }
                }
                self.set_matched(Some(id));
            }
            _ => {
                // Unknown or ambiguous: nothing is chosen for the device, but Auto still decodes
                // with the binary parser, not with a HEX one picked by hand.
                if wrong_parser {
                    if let Some(active) = status.dictionary.as_ref() {
                        self.queue_update(
                            &active.dictionary_id,
                            AUTO_PARSER_TYPE,
                            expected_generation,
                            None,
                        )
                        .await?;
                    }
                }
                self.set_matched(None)
            }
        }
        self.set_selection(true);
        Ok(self.status())
    }

    fn set_matched(&self, matched: Option<&str>) {
        if let Some(identity) = self.status.lock().unwrap().identity.as_mut() {
            identity.matched_dictionary_id = matched.map(str::to_string);
        }
    }

    /// With `parser.identity`, a dictionary chosen by hand stays until the user goes back to Auto.
    fn set_selection(&self, auto: bool) {
        if self.identity.is_some() {
            self.auto.store(auto, Ordering::Release);
            self.status.lock().unwrap().selection = Some(if auto { "auto" } else { "pinned" });
        }
    }

    pub async fn activate(
        &self,
        dictionary_id: &str,
        parser_type: &str,
        expected_generation: u64,
    ) -> Result<DictionaryStatus, String> {
        self.activate_configured(dictionary_id, parser_type, expected_generation, None)
            .await
    }

    /// Like `activate`, naming the configured entry it comes from. Needed when
    /// several files hold identical bytes: they share one `dictionary_id`, so the
    /// id alone cannot say which file Reload and `parser.watch` should follow.
    pub async fn activate_configured(
        &self,
        dictionary_id: &str,
        parser_type: &str,
        expected_generation: u64,
        configured_index: Option<usize>,
    ) -> Result<DictionaryStatus, String> {
        if let Some(index) = configured_index {
            // One critical section: validate the entry, check the generation and move the
            // choice. A delayed request must not redirect later reloads to another file.
            let mut status = self.status.lock().unwrap();
            let entry = status
                .configured
                .get(index)
                .ok_or("unknown configured dictionary index")?;
            if entry.dictionary.as_ref().map(|d| d.dictionary_id.as_str()) != Some(dictionary_id) {
                return Err("configured dictionary index does not match dictionary_id".into());
            }
            let already_active = status.dictionary.as_ref().map(|d| d.dictionary_id.as_str())
                == Some(dictionary_id)
                && status.parser_type == parser_type;
            if already_active {
                // Identical bytes under another file: decoding does not change, only the
                // file that Reload follows.
                if status.generation != expected_generation {
                    return Err(format!(
                        "generation conflict: active generation is {}",
                        status.generation
                    ));
                }
                status.active_index = Some(index);
                drop(status);
                self.set_selection(false);
                return Ok(self.status());
            }
        }
        let before = self.status();
        let confirms_active = before.dictionary.as_ref().map(|d| d.dictionary_id.as_str())
            == Some(dictionary_id)
            && before.parser_type == parser_type;
        self.queue_update(dictionary_id, parser_type, expected_generation, None)
            .await?;
        if configured_index.is_some() {
            self.status.lock().unwrap().active_index = configured_index;
        }
        // Confirming the dictionary that is already active succeeds whatever generation was named,
        // as it always did. It only decides the mode when it names the current generation: a stale
        // request must not take the source out of Auto.
        if !confirms_active || before.generation == expected_generation {
            self.set_selection(false);
        }
        Ok(self.status())
    }

    /// Re-read the configured file behind the active dictionary and activate it.
    ///
    /// For the rebuild loop: the firmware build overwrites the dictionary
    /// file in place, while the startup snapshot keeps decoding with the old
    /// one. A missing or invalid file leaves the active dictionary untouched.
    pub async fn reload(&self, expected_generation: u64) -> Result<ReloadOutcome, String> {
        if self.auto.load(Ordering::Acquire) {
            return Err("reload does not apply in Auto: a changed file does not mean the device runs new firmware; pick a dictionary first".into());
        }
        let status = self.status();
        // Checked up front: an unchanged file must not hide that another client
        // changed the dictionary since the caller last looked.
        if status.generation != expected_generation {
            return Err(format!(
                "generation conflict: active generation is {}",
                status.generation
            ));
        }
        let active = status
            .dictionary
            .as_ref()
            .ok_or("no active dictionary to reload")?;
        let index = status
            .active_index
            .ok_or("the active dictionary was uploaded, not read from a configured file; select a configured dictionary first")?;
        // The file holds a newer build than this entry (a folder keeps the old one): follow it.
        let index = if status.configured[index].superseded {
            let path = &status.configured[index].path;
            status
                .configured
                .iter()
                .position(|c| !c.superseded && c.dictionary.is_some() && &c.path == path)
                .ok_or("the file is gone or its new content cannot be used")?
        } else {
            index
        };
        let path = status.configured[index].path.clone();
        // Stamp before reading: a write that lands after the read stays "changed".
        let stamp = file_stamp(&path);
        let info = read_dictionary_file(&path)
            .map_err(|e| format!("cannot read {path}: {e}"))
            .and_then(|json| {
                self.stage_bytes(&json, Origin::Configured)
                    .map_err(|e| format!("{path}: {e}"))
            })?;
        if info.dictionary_id == active.dictionary_id {
            // Same bytes (for example a touched file): the hint is stale, not the dictionary.
            self.status.lock().unwrap().configured[index].stamp = stamp;
            return Ok(ReloadOutcome {
                reloaded: false,
                path,
                dictionary: info,
                status: self.status(),
            });
        }
        self.queue_update(
            &info.dictionary_id,
            &status.parser_type,
            expected_generation,
            None,
        )
        .await?;
        let kept = self
            .directory()
            .join(format!("{}.json", active.dictionary_id))
            .exists();
        {
            let mut current = self.status.lock().unwrap();
            // The build the device may still run stays in the catalog, as a rescan would keep it.
            let old = current.configured.get(index).cloned();
            // Keep the selector bound to the file: it now holds the new content.
            if let Some(item) = current.configured.get_mut(index) {
                item.dictionary = Some(info.clone());
                item.error = None;
                item.stamp = stamp;
            }
            current.active_index = Some(index);
            let carried = current.configured.iter().any(|item| {
                item.dictionary.as_ref().map(|d| &d.dictionary_id) == Some(&active.dictionary_id)
            });
            if let Some(mut old) = old.filter(|_| kept && !carried) {
                old.superseded = true;
                current.configured.push(old);
            }
        }
        // Frequent rebuilds must not exhaust the per-source staging budget. The status lock is
        // released first: the receive path takes `staged` and `status` one after the other.
        self.evict_stale();
        Ok(ReloadOutcome {
            reloaded: true,
            path,
            dictionary: info,
            status: self.status(),
        })
    }

    /// `parser.watch`: reload the active file whenever a rebuild overwrites it.
    ///
    /// Polls file stamps (no platform watcher), waits until the file stops
    /// changing so a half-written dictionary is not read, and tries each version
    /// once: a bad file is reported in `watch_error` until it changes again.
    /// Ends when the UART source stops.
    pub async fn watch_active_file(self) {
        const POLL: Duration = Duration::from_secs(1);
        const SETTLE: Duration = Duration::from_millis(500);
        let mut failed: Option<Option<FileStamp>> = None;
        loop {
            tokio::time::sleep(POLL).await;
            if self.updates.is_closed() {
                return;
            }
            if self.auto.load(Ordering::Acquire) {
                continue; // the identity from the stream decides, not the file
            }
            let status = self.status();
            let Some(item) = status.active_index.and_then(|i| status.configured.get(i)) else {
                continue;
            };
            if !(item.changed_on_disk || item.superseded) {
                failed = None;
                continue;
            }
            let seen = file_stamp(&item.path);
            if failed == Some(seen) {
                continue;
            }
            tokio::time::sleep(SETTLE).await;
            if file_stamp(&item.path) != seen {
                continue; // still being written; look again next round
            }
            match self.reload(self.status().generation).await {
                Ok(outcome) => {
                    failed = None;
                    self.status.lock().unwrap().watch_error = None;
                    if outcome.reloaded {
                        tracing::info!(
                            "[{}] dictionary reloaded from {}",
                            status.source_id,
                            outcome.path
                        );
                    }
                }
                // Another client changed the dictionary first; evaluate again.
                Err(e) if e.contains("generation conflict") => {}
                Err(e) => {
                    tracing::warn!(
                        "[{}] automatic dictionary reload failed: {e}",
                        status.source_id
                    );
                    self.status.lock().unwrap().watch_error = Some(e);
                    failed = Some(seen);
                }
            }
        }
    }

    /// A staged dictionary as a snapshot file, a parser config and a built parser.
    fn prepare(
        &self,
        dictionary_id: &str,
        parser_type: &str,
    ) -> Result<(ParserConfig, Box<dyn StreamParser>, DictionaryInfo), String> {
        self.ensure_staged(dictionary_id)?;
        // One lock for both reads: a reload may drop the entry between two of them.
        let (config, info) = {
            let staged = self.staged.lock().unwrap();
            let db = staged
                .get(dictionary_id)
                .ok_or("dictionary is not staged for this source")?;
            let dir = self.directory();
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let path = dir.join(format!("{dictionary_id}.json"));
            // Re-create from owned bytes: file edits cannot silently change the binding.
            atomic_write_file(&path, db.json.as_bytes()).map_err(|e| e.to_string())?;
            let config = ParserConfig {
                parser_type: parser_type.into(),
                database: Some(path.to_string_lossy().into_owned().into()),
                raw_capture: self.parser_raw_capture,
                ..Default::default()
            };
            (config, db.info.clone())
        };
        let parser = try_create_dictionary_parser(&config)?;
        self.capture_raw.store(true, Ordering::Release);
        Ok((config, parser, info))
    }

    async fn queue_update(
        &self,
        dictionary_id: &str,
        parser_type: &str,
        expected_generation: u64,
        arm: Option<Regex>,
    ) -> Result<DictionaryStatus, String> {
        let (config, parser, info) = self.prepare(dictionary_id, parser_type)?;
        let (ack, receive) = oneshot::channel();
        let deadline = Instant::now() + APPLY_TIMEOUT;
        let update = Update {
            config,
            parser,
            info,
            expected_generation,
            arm,
            deadline,
            ack,
        };
        tokio::time::timeout_at(deadline, async {
            self.updates
                .send(update)
                .await
                .map_err(|_| "UART source stopped".to_string())?;
            receive
                .await
                .map_err(|_| "UART source stopped before acknowledgement".to_string())?
        })
        .await
        .map_err(|_| "activation timed out; query dictionary.status before retrying".to_string())?
    }
}

impl DictionaryRuntime {
    /// Snapshot the initial parser too; never reread a mutable user DB on reconnect.
    pub fn current_config(&self, mut config: ParserConfig) -> Result<ParserConfig, String> {
        if let Some(db) = self.control.status().dictionary {
            let dir = self.control.directory();
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let path = dir.join(format!("{}.json", db.dictionary_id));
            if !path.exists() {
                let staged = self.control.staged.lock().unwrap();
                let json = &staged
                    .get(&db.dictionary_id)
                    .ok_or("the active dictionary was replaced; retry")?
                    .json;
                atomic_write_file(&path, json.as_bytes()).map_err(|e| e.to_string())?;
            }
            config.database = Some(path.to_string_lossy().into_owned().into());
        }
        Ok(config)
    }

    /// Preserve received bytes before decoding, including ambiguous FWU intervals.
    /// Reuse the open file; rotation starts a self-contained raw stream + DB snapshots.
    pub fn record_raw(&mut self, bytes: &[u8]) -> Result<(), String> {
        if !self.control.capture_raw.load(Ordering::Acquire) {
            return Ok(());
        }
        let dir = self.control.directory();
        let path = dir.join(format!("{}-uart.bin", self.control.artifact_name));
        if self.raw.as_ref().map(|(p, _)| p) != Some(&path) {
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let previous = self
                .raw
                .as_ref()
                .and_then(|(p, _)| p.parent().map(PathBuf::from));
            for db in self.control.staged.lock().unwrap().values() {
                atomic_write_file(
                    &dir.join(format!("{}.json", db.info.dictionary_id)),
                    db.json.as_bytes(),
                )
                .map_err(|e| e.to_string())?;
            }
            // Catalog entries that are not in memory (an old build kept for a rollback) have
            // their snapshot in the previous session only: carry it over.
            if let Some(previous) = previous {
                let listed: Vec<String> = self
                    .control
                    .status
                    .lock()
                    .unwrap()
                    .configured
                    .iter()
                    .filter_map(|c| {
                        c.dictionary
                            .as_ref()
                            .map(|d| format!("{}.json", d.dictionary_id))
                    })
                    .collect();
                for name in listed {
                    let target = dir.join(&name);
                    if !target.exists() {
                        if let Ok(bytes) = std::fs::read(previous.join(&name)) {
                            atomic_write_file(&target, &bytes).map_err(|e| e.to_string())?;
                        }
                    }
                }
            }
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .map_err(|e| e.to_string())?;
            let offset = file.metadata().map_err(|e| e.to_string())?.len();
            let mut status = self.control.status.lock().unwrap();
            status.raw_file = Some(
                std::fs::canonicalize(&path)
                    .map_err(|e| e.to_string())?
                    .to_string_lossy()
                    .into_owned(),
            );
            status.raw_offset = offset;
            atomic_write_file(
                &dir.join(format!("{}-initial.json", self.control.artifact_name)),
                &serde_json::to_vec_pretty(&*status).map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?;
            self.raw = Some((path, file));
        }
        self.raw
            .as_mut()
            .unwrap()
            .1
            .write_all(bytes)
            .map_err(|e| e.to_string())?;
        let mut status = self.control.status.lock().unwrap();
        status.raw_offset += bytes.len() as u64;
        status.raw_error = None;
        Ok(())
    }

    /// A failed optional raw sink must not stop normal UART decoding.
    pub fn disable_raw(&mut self, error: String) {
        self.control.capture_raw.store(false, Ordering::Release);
        self.raw = None;
        self.control.status.lock().unwrap().raw_error = Some(error);
    }

    /// Called between RX feeds; only this owner may arm or replace the parser.
    pub fn apply_next(
        &mut self,
        parser: &mut Box<dyn StreamParser>,
        config: &mut ParserConfig,
    ) -> Option<ActivationResult> {
        let update = self.updates.try_recv().ok()?;
        let ack = update.ack;
        let mut lines = Vec::new();
        let result = (|| {
            if ack.is_closed() || Instant::now() >= update.deadline {
                return Err("activation expired before apply".into());
            }
            let status = self.control.status();
            let same = status.dictionary.as_ref() == Some(&update.info)
                && status.parser_type == update.config.parser_type;
            if update.arm.is_none() && same {
                // A stale confirmation still succeeds, and so does one that changes nothing: only
                // disarming a matcher ends a line, a half-seen identity marker must survive.
                if status.generation == update.expected_generation && self.armed.is_some() {
                    lines.extend(self.reset_anchor(parser));
                    self.armed = None;
                    self.control.status.lock().unwrap().armed = None;
                }
                return Ok(self.control.status());
            }
            if status.generation != update.expected_generation {
                return Err(format!(
                    "generation conflict: active generation is {}",
                    status.generation
                ));
            }
            if let Some(regex) = update.arm {
                if status.parser_type != "zephyr-dict" {
                    return Err("activate_on_regex requires zephyr-dict parser".into());
                }
                if same {
                    return Err("dictionary is already active".into());
                }
                lines.extend(self.reset_anchor(parser));
                self.control.status.lock().unwrap().armed = Some(ArmedStatus {
                    dictionary_id: update.info.dictionary_id.clone(),
                    activate_on_regex: regex.as_str().into(),
                });
                self.armed = Some(Armed {
                    config: update.config,
                    parser: Mutex::new(update.parser),
                    info: update.info,
                    regex,
                });
                self.scan = LineScan::default();
                return Ok(self.control.status());
            }
            if let Err(e) = self.record_raw(&[]) {
                self.disable_raw(e);
            }
            // Flush a possible marker prefix through the OLD parser before switching.
            lines.extend(self.reset_anchor(parser));
            let next = self.switch(
                parser,
                config,
                update.parser,
                update.config,
                update.info,
                serde_json::json!({"reason": "explicit"}),
            )?;
            self.armed = None;
            lines.push(format!(
                "[dictionary: generation {}; DB {}; partial record discarded; explicit boundary]",
                next.generation,
                next.dictionary.as_ref().unwrap().dictionary_id
            ));
            Ok(next)
        })();
        Some((result, ack, lines))
    }

    fn switch(
        &mut self,
        parser: &mut Box<dyn StreamParser>,
        config: &mut ParserConfig,
        next_parser: Box<dyn StreamParser>,
        next_config: ParserConfig,
        info: DictionaryInfo,
        mut event: serde_json::Value,
    ) -> Result<DictionaryStatus, String> {
        let mut status = self.control.status.lock().unwrap();
        let mut next = status.clone();
        next.generation += 1;
        next.parser_type = next_config.parser_type.clone();
        next.dictionary = Some(info);
        next.armed = None;
        let dir = self.control.directory();
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let mut history = OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join(format!("{}-changes.jsonl", self.control.artifact_name)))
            .map_err(|e| e.to_string())?;
        event["timestamp"] = serde_json::json!(chrono::Local::now().to_rfc3339());
        event["previous"] = serde_json::json!(*status);
        event["active"] = serde_json::json!(next);
        event["partial_record_discarded"] = serde_json::json!(true);
        writeln!(history, "{event}").map_err(|e| e.to_string())?;
        *parser = next_parser;
        *config = next_config;
        *status = next.clone();
        drop(status);
        if let Some(active) = &next.dictionary {
            self.control.evict_catalog(&active.dictionary_id);
        }
        Ok(next)
    }

    /// Match actual console bytes, never strings manufactured by a candidate DB.
    /// A complete marker line is consumed; bytes after its LF use the new parser.
    pub fn feed(
        &mut self,
        parser: &mut Box<dyn StreamParser>,
        config: &mut ParserConfig,
        bytes: &[u8],
    ) -> Vec<String> {
        let mut lines = self.expire_anchor(parser);
        let Some(armed) = self.armed.take() else {
            if self.control.identity.is_some() {
                lines.extend(self.feed_identity(parser, config, bytes));
            } else {
                lines.extend(parser.feed(bytes));
            }
            return lines;
        };
        match self.scan.scan(bytes, MAX_ANCHOR_LINE, &mut |line| {
            armed.regex.is_match(line)
        }) {
            Scanned::Passed(passthrough) => {
                lines.extend(parser.feed(&passthrough));
                self.armed = Some(armed);
            }
            Scanned::Matched {
                passthrough,
                line: anchor,
                raw,
                rest,
            } => {
                lines.extend(parser.feed(&passthrough));
                let status = self.control.status();
                let boundary = if status.raw_error.is_none() {
                    status.raw_offset.checked_sub((bytes.len() - rest) as u64)
                } else {
                    None
                };
                let event = serde_json::json!({"reason": "anchor", "anchor_line": anchor,
                    "anchor_raw_offset": boundary});
                match self.switch(parser, config, armed.parser.into_inner().unwrap(), armed.config, armed.info, event) {
                    Ok(next) => lines.push(format!(
                        "[dictionary: generation {}; DB {}; auto-activated by raw UART anchor {:?}]",
                        next.generation, next.dictionary.as_ref().unwrap().dictionary_id, anchor)),
                    Err(error) => {
                        self.control.status.lock().unwrap().armed = None;
                        lines.push(format!("[dictionary: anchor activation failed; disarmed: {error}]"));
                        lines.extend(parser.feed(&raw));
                    }
                }
                // The armed matcher is done: what follows is read as any other bytes, so an identity
                // line right behind it is seen.
                lines.extend(self.feed(parser, config, &bytes[rest..]));
            }
        }
        lines
    }

    /// Look for the identity line and, in Auto, follow it. The raw line is passed on unchanged,
    /// so it stays in the log, and one system line says what was made of it. A pinned
    /// dictionary is not switched, but the identity is still recorded.
    fn feed_identity(
        &mut self,
        parser: &mut Box<dyn StreamParser>,
        config: &mut ParserConfig,
        bytes: &[u8],
    ) -> Vec<String> {
        let mut lines = Vec::new();
        // A read can hold several identity lines (two boots close together) and the start of one
        // that ends in the next read: the scanner sees all of it, and keeps the unfinished line.
        let mut remaining = bytes;
        loop {
            let Some(matcher) = self.control.identity.as_ref() else {
                lines.extend(parser.feed(remaining));
                break;
            };
            match self.scan.scan(remaining, MAX_ANCHOR_LINE, &mut |line| {
                matcher.regex.is_match(line)
            }) {
                Scanned::Passed(passthrough) => {
                    lines.extend(parser.feed(&passthrough));
                    break;
                }
                Scanned::Matched {
                    passthrough,
                    line,
                    raw,
                    rest,
                } => {
                    let token = matcher
                        .regex
                        .captures(&line)
                        .and_then(|captures| captures.get(1))
                        .map_or(line.clone(), |group| group.as_str().to_string());
                    lines.extend(parser.feed(&passthrough));
                    lines.extend(parser.feed(&raw));
                    let status = self.control.status();
                    let boundary = if status.raw_error.is_none() {
                        status
                            .raw_offset
                            .checked_sub((remaining.len() - rest) as u64)
                    } else {
                        None
                    };
                    lines.extend(
                        self.apply_identity(parser, config, &status, &token, &line, boundary),
                    );
                    remaining = &remaining[rest..];
                }
            }
        }
        lines
    }

    /// What the catalog makes of an identity: switch, already active, unknown or ambiguous.
    fn apply_identity(
        &mut self,
        parser: &mut Box<dyn StreamParser>,
        config: &mut ParserConfig,
        status: &DictionaryStatus,
        token: &str,
        line: &str,
        boundary: Option<u64>,
    ) -> Vec<String> {
        let short = short_identity(token);
        let active = status.dictionary.as_ref().map(|d| d.dictionary_id.as_str());
        // The catalog: every staged dictionary, configured or uploaded. The id is unique per
        // content, so two identical files are one entry and are not ambiguous.
        let mut ids = self.control.carriers(token);
        if ids.is_empty() {
            // A build the device runs may be newer than the last scan. Looking now, on the receive
            // path, keeps the switch exactly at this line: no record decodes with the wrong dictionary.
            let _ = self.control.rescan();
            ids = self.control.carriers(token);
        }
        let fresh = self.control.status();
        let status = &fresh;
        let keeping = status
            .active_index
            .and_then(|i| status.configured.get(i))
            .map_or("the active dictionary".to_string(), |c| {
                entry_label(&c.path, &status.configured)
            });
        let [id] = ids.as_slice() else {
            self.control.record_identity(token, None);
            return vec![if !self.control.auto.load(Ordering::Acquire) {
                format!("[dictionary: firmware identity {short} → no single dictionary carries it; pinned, not switching]")
            } else if ids.is_empty() {
                format!("[dictionary: firmware identity {short} → not in the catalog; keeping {keeping}]")
            } else {
                format!("[dictionary: firmware identity {short} → ambiguous, {} different dictionaries carry it; keeping {keeping}]", ids.len())
            }];
        };
        let id = id.to_string();
        // A configured file names itself; an uploaded dictionary is known by its id.
        let index = status.configured.iter().position(|c| {
            c.dictionary.as_ref().map(|d| d.dictionary_id.as_str()) == Some(id.as_str())
        });
        let label = index.map_or_else(
            || format!("uploaded #{}", &id[..id.len().min(8)]),
            |i| entry_label(&status.configured[i].path, &status.configured),
        );
        if !self.control.auto.load(Ordering::Acquire) {
            // Pinned by hand: remember what the device runs, so Back to auto knows it.
            self.control.record_identity(token, Some(&id));
            return vec![format!(
                "[dictionary: firmware identity {short} → {label}; pinned, not switching]"
            )];
        }
        // Active but decoded with another parser type (a HEX one picked by hand): not "already".
        if active == Some(id.as_str()) && status.parser_type == AUTO_PARSER_TYPE {
            self.control.record_identity(token, Some(&id));
            return vec![format!(
                "[dictionary: firmware identity {short} → {label}; already active]"
            )];
        }
        let outcome = self.control.prepare(&id, "zephyr-dict").and_then(
            |(next_config, next_parser, info)| {
                let event = serde_json::json!({"reason": "identity", "identity": token,
                "anchor_line": line, "anchor_raw_offset": boundary});
                self.switch(parser, config, next_parser, next_config, info, event)
            },
        );
        match outcome {
            Ok(next) => {
                self.control.status.lock().unwrap().active_index = index;
                self.control.record_identity(token, Some(&id));
                vec![format!(
                    "[dictionary: firmware identity {short} → {label}; switched to it, generation {}]",
                    next.generation
                )]
            }
            Err(error) => {
                self.control.record_identity(token, None);
                vec![format!("[dictionary: firmware identity {short} → {label} cannot be used: {error}; keeping {keeping}]")]
            }
        }
    }

    /// A raw-line matcher is looking at the stream: the armed one, or the identity one.
    fn scanning(&self) -> bool {
        self.armed.is_some() || self.control.identity.is_some()
    }

    /// Flush partial console bytes before reconnect/rearming/explicit activation.
    pub fn reset_anchor(&mut self, parser: &mut Box<dyn StreamParser>) -> Vec<String> {
        if !self.scanning() {
            return Vec::new();
        }
        parser.feed(&self.scan.flush())
    }

    fn expire_anchor(&mut self, parser: &mut Box<dyn StreamParser>) -> Vec<String> {
        if self.scanning() && self.scan.expired(ANCHOR_LINE_TIMEOUT) {
            let mut lines = self.reset_anchor(parser);
            self.scan.give_up();
            lines.push("[dictionary: incomplete anchor line timed out; keeping active DB]".into());
            lines
        } else {
            Vec::new()
        }
    }

    pub fn on_idle(&mut self, parser: &mut Box<dyn StreamParser>, idle: Duration) -> Vec<String> {
        let mut lines = self.expire_anchor(parser);
        // Only the identity scanner gives up early; an armed `activate_on_regex` keeps waiting
        // for the rest of its line for ANCHOR_LINE_TIMEOUT, as it always did.
        if self.armed.is_none()
            && self.scanning()
            && !self.scan.pending.is_empty()
            && idle >= ANCHOR_IDLE_FLUSH
        {
            lines.extend(self.reset_anchor(parser));
            self.scan.give_up();
        }
        lines.extend(parser.on_idle(idle));
        lines
    }
}

/// What to call a catalog entry in one line: the shortest tail of its path that no other entry has.
/// When every file has the same name (a folder of builds) the folders carry the meaning, and the
/// Zephyr folder that holds the file is not one of them: `outside/cpuapp/gwl/zephyr/log_dictionary.json`
/// and `inside/gwl/zephyr/log_dictionary.json` are `cpuapp/gwl` and `inside/gwl`, not both `gwl`.
fn entry_label(path: &str, all: &[ConfiguredDictionary]) -> String {
    let file = |p: &str| p.rsplit(['/', '\\']).next().unwrap_or(p).to_string();
    let same_file = all.len() > 1 && all.iter().all(|c| file(&c.path) == file(path));
    let parts = |p: &str| -> Vec<String> {
        let mut list: Vec<String> = p
            .split(['/', '\\'])
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
        let name = list.pop().unwrap_or_default();
        if list.len() > 1 && list.last().map(String::as_str) == Some("zephyr") {
            list.pop();
        }
        if !same_file {
            list.push(name);
        }
        list
    };
    let mine = parts(path);
    let others: Vec<Vec<String>> = all
        .iter()
        .filter(|c| c.path != path)
        .map(|c| parts(&c.path))
        .collect();
    let tail = |list: &[String], size: usize| list[list.len().saturating_sub(size)..].join("/");
    (1..=mine.len())
        .find(|&size| {
            !others
                .iter()
                .any(|other| tail(other, size) == tail(&mine, size))
        })
        .map(|size| tail(&mine, size))
        .unwrap_or_else(|| mine.last().cloned().unwrap_or_else(|| file(path)))
}

/// The end of an identity: the start is usually a fixed prefix.
fn short_identity(token: &str) -> String {
    let chars: Vec<char> = token.chars().collect();
    if chars.len() <= 14 {
        token.to_string()
    } else {
        format!("…{}", chars[chars.len() - 12..].iter().collect::<String>())
    }
}

#[cfg(all(test, unix))]
#[path = "dictionary_tests.rs"]
mod tests;
