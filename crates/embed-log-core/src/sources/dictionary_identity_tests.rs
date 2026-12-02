use super::*;
use super::anchors::apply;
use crate::config::models::{DictionaryPaths, IdentityConfig};

const REGEX: &str = r"^@@ID:([0-9a-f]{8})$";

/// A dictionary that decodes record() to `message` and carries `identity` in `fw_id`.
fn identified(message: &str, identity: Option<&str>) -> String {
    let mut value: serde_json::Value = serde_json::from_str(&dictionary(message)).unwrap();
    if let Some(identity) = identity {
        value["fw_id"] = identity.into();
    }
    value.to_string()
}

struct Catalog {
    dir: PathBuf,
    control: DictionaryControl,
    runtime: DictionaryRuntime,
    parser: Box<dyn StreamParser>,
    config: ParserConfig,
}

/// A catalog of the given `(file, message, identity)` entries, the first one active.
fn catalog(entries: &[(&str, &str, Option<&str>)]) -> Catalog {
    let (dir, manager) = setup();
    std::fs::create_dir_all(&dir).unwrap();
    let paths = entries
        .iter()
        .map(|(file, message, identity)| {
            let path = dir.join(file);
            std::fs::write(&path, identified(message, *identity)).unwrap();
            path.display().to_string()
        })
        .collect();
    let config = ParserConfig {
        parser_type: "zephyr-dict".into(),
        database: Some(DictionaryPaths::Multiple(paths)),
        identity: Some(IdentityConfig {
            line_regex: REGEX.into(),
            db_field: "fw_id".into(),
        }),
        ..Default::default()
    };
    let (control, runtime) = DictionaryControl::new("UART_A", &config, manager).unwrap();
    let config = runtime.current_config(config).unwrap();
    let parser = create_parser(&config);
    Catalog { dir, control, runtime, parser, config }
}

impl Catalog {
    fn feed(&mut self, bytes: &[u8]) -> Vec<String> {
        self.runtime.feed(&mut self.parser, &mut self.config, bytes)
    }

    /// The identity line the firmware sends: LF before and CRLF after.
    fn identity_line(&mut self, identity: &str) -> Vec<String> {
        self.feed(format!("\r\n@@ID:{identity}\r\n").as_bytes())
    }

    fn decoded(&mut self) -> Vec<String> {
        self.feed(&record())
    }
}

fn contains(lines: &[String], text: &str) -> bool {
    lines.iter().any(|l| l.contains(text))
}

#[test]
fn a_known_identity_switches_to_its_dictionary_and_keeps_the_raw_line() {
    let mut c = catalog(&[
        ("a.json", "image-A", Some("aaaaaaaa")),
        ("b.json", "image-B", Some("bbbbbbbb")),
    ]);
    assert!(c.decoded().iter().any(|l| l.ends_with("image-A")));
    assert_eq!(c.control.status().selection, Some("auto"));

    let lines = c.identity_line("bbbbbbbb");
    assert!(contains(&lines, "@@ID:bbbbbbbb"), "the raw line stays visible: {lines:?}");
    assert!(contains(&lines, "→ ") && contains(&lines, "b.json; switched to it, generation 1"), "{lines:?}");
    let status = c.control.status();
    assert_eq!((status.generation, status.active_index), (1, Some(1)));
    let seen = status.identity.unwrap();
    assert_eq!(seen.last_seen.as_deref(), Some("bbbbbbbb"));
    assert_eq!(seen.matched_dictionary_id, status.dictionary.map(|d| d.dictionary_id));
    assert!(c.decoded().iter().any(|l| l.ends_with("image-B")));
    std::fs::remove_dir_all(c.dir).ok();
}

#[test]
fn the_identity_of_the_active_dictionary_changes_nothing_but_is_still_reported() {
    let mut c = catalog(&[("a.json", "image-A", Some("aaaaaaaa")), ("b.json", "image-B", Some("bbbbbbbb"))]);
    let lines = c.identity_line("aaaaaaaa");
    assert!(contains(&lines, "already active") && contains(&lines, "@@ID:aaaaaaaa"), "{lines:?}");
    let status = c.control.status();
    assert_eq!(status.generation, 0);
    assert!(status.identity.unwrap().matched_dictionary_id.is_some());
    // A partial record is not discarded by an identity that changes nothing.
    let bytes = record();
    c.feed(&bytes[..9]);
    c.identity_line("aaaaaaaa");
    assert!(c.feed(&bytes[9..]).iter().all(|l| !l.contains("partial")));
    std::fs::remove_dir_all(c.dir).ok();
}

#[test]
fn an_unknown_identity_keeps_the_dictionary_and_says_so() {
    let mut c = catalog(&[("a.json", "image-A", Some("aaaaaaaa"))]);
    let lines = c.identity_line("cccccccc");
    assert!(contains(&lines, "not in the catalog") && contains(&lines, "keeping"), "{lines:?}");
    let status = c.control.status();
    assert_eq!(status.generation, 0);
    let seen = status.identity.unwrap();
    assert_eq!(seen.last_seen.as_deref(), Some("cccccccc"));
    assert!(seen.matched_dictionary_id.is_none());
    assert!(c.decoded().iter().any(|l| l.ends_with("image-A")));
    std::fs::remove_dir_all(c.dir).ok();
}

#[test]
fn two_different_dictionaries_with_one_identity_are_ambiguous_and_never_guessed() {
    let mut c = catalog(&[
        ("a.json", "image-A", Some("aaaaaaaa")),
        ("b1.json", "image-B", Some("bbbbbbbb")),
        ("b2.json", "image-C", Some("bbbbbbbb")),
    ]);
    let lines = c.identity_line("bbbbbbbb");
    assert!(contains(&lines, "ambiguous"), "{lines:?}");
    assert_eq!(c.control.status().generation, 0);
    std::fs::remove_dir_all(c.dir).ok();
}

#[test]
fn identical_files_with_one_identity_are_not_ambiguous() {
    let mut c = catalog(&[
        ("a.json", "image-A", Some("aaaaaaaa")),
        ("b1.json", "image-B", Some("bbbbbbbb")),
        ("b2.json", "image-B", Some("bbbbbbbb")),
    ]);
    assert!(contains(&c.identity_line("bbbbbbbb"), "switched to it"));
    std::fs::remove_dir_all(c.dir).ok();
}

#[test]
fn a_dictionary_without_the_field_is_never_matched() {
    let mut c = catalog(&[("a.json", "image-A", None), ("b.json", "image-B", Some("bbbbbbbb"))]);
    assert!(contains(&c.identity_line("aaaaaaaa"), "not in the catalog"));
    assert!(c.control.status().configured[0].dictionary.as_ref().unwrap().identity.is_none());
    std::fs::remove_dir_all(c.dir).ok();
}

#[test]
fn a_line_that_does_not_fit_the_regex_or_is_not_a_whole_line_is_ordinary_text() {
    let mut c = catalog(&[("a.json", "image-A", Some("aaaaaaaa")), ("b.json", "image-B", Some("bbbbbbbb"))]);
    let lines = c.feed(b"\r\n@@ID:bbbbbbbb extra\r\nnote @@ID:bbbbbbbb\r\n");
    assert!(!contains(&lines, "firmware identity"), "{lines:?}");
    assert_eq!(c.control.status().generation, 0);
    std::fs::remove_dir_all(c.dir).ok();
}

#[test]
fn an_identity_split_over_reads_still_matches() {
    let mut c = catalog(&[("a.json", "image-A", Some("aaaaaaaa")), ("b.json", "image-B", Some("bbbbbbbb"))]);
    c.feed(b"\r\n@@ID:bb");
    let lines = c.feed(b"bbbbbb\r\n");
    assert!(contains(&lines, "switched to it"), "{lines:?}");
    std::fs::remove_dir_all(c.dir).ok();
}

#[tokio::test]
async fn pinning_stops_following_the_device_and_auto_returns_to_it() {
    let mut c = catalog(&[("a.json", "image-A", Some("aaaaaaaa")), ("b.json", "image-B", Some("bbbbbbbb"))]);
    let id_a = c.control.status().configured[0].dictionary.clone().unwrap().dictionary_id;
    let id_b = c.control.status().configured[1].dictionary.clone().unwrap().dictionary_id;

    // The device runs B, the user pins A.
    c.identity_line("bbbbbbbb");
    let control = c.control.clone();
    let task = tokio::spawn(async move { control.activate_configured(&id_a, "zephyr-dict", 1, Some(0)).await });
    let status = apply(&mut c.runtime, &mut c.parser, &mut c.config, task).await.unwrap();
    assert_eq!((status.selection, status.generation), (Some("pinned"), 2));

    // A pinned choice is not overridden, but the identity is still reported and recorded,
    // even a new one, so that Back to auto knows what the device runs now.
    let lines = c.identity_line("bbbbbbbb");
    assert!(contains(&lines, "pinned, not switching"), "{lines:?}");
    assert!(contains(&c.identity_line("cccccccc"), "pinned, not switching"));
    assert_eq!(c.control.status().generation, 2);
    assert_eq!(c.control.status().identity.unwrap().last_seen.as_deref(), Some("cccccccc"));
    c.identity_line("bbbbbbbb");

    // Auto: the last identity seen was B's, so it goes back to B at once.
    let control = c.control.clone();
    let task = tokio::spawn(async move { control.auto(2).await });
    let status = apply(&mut c.runtime, &mut c.parser, &mut c.config, task).await.unwrap();
    assert_eq!(status.selection, Some("auto"));
    assert_eq!(status.dictionary.unwrap().dictionary_id, id_b);
    assert!(c.decoded().iter().any(|l| l.ends_with("image-B")));
    std::fs::remove_dir_all(c.dir).ok();
}

#[test]
fn auto_needs_an_identity_and_reload_does_not_apply_in_auto() {
    let c = catalog(&[("a.json", "image-A", Some("aaaaaaaa"))]);
    let reload = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
    let err = reload.block_on(c.control.reload(0)).unwrap_err();
    assert!(err.contains("does not apply in Auto"), "{err}");

    let (dir, manager) = setup();
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("only.json");
    std::fs::write(&path, dictionary("image-A")).unwrap();
    let plain = ParserConfig {
        parser_type: "zephyr-dict".into(),
        database: Some(path.display().to_string().into()),
        ..Default::default()
    };
    let (control, _runtime) = DictionaryControl::new("UART_A", &plain, manager).unwrap();
    assert!(reload.block_on(control.auto(0)).unwrap_err().contains("not configured"));
    std::fs::remove_dir_all(dir).ok();
    std::fs::remove_dir_all(c.dir).ok();
}

#[test]
fn the_history_records_the_identity_switch() {
    let mut c = catalog(&[("a.json", "image-A", Some("aaaaaaaa")), ("b.json", "image-B", Some("bbbbbbbb"))]);
    c.identity_line("bbbbbbbb");
    let history = std::fs::read_dir(c.dir.join("dictionaries"))
        .unwrap()
        .filter_map(Result::ok)
        .find(|e| e.file_name().to_string_lossy().ends_with("-changes.jsonl"))
        .unwrap();
    let event: serde_json::Value =
        serde_json::from_str(std::fs::read_to_string(history.path()).unwrap().lines().last().unwrap()).unwrap();
    assert_eq!(event["reason"], "identity");
    assert_eq!(event["identity"], "bbbbbbbb");
    assert_eq!(event["anchor_line"], "@@ID:bbbbbbbb");
    std::fs::remove_dir_all(c.dir).ok();
}

fn staged_count(c: &Catalog) -> usize {
    c.control.staged.lock().unwrap().len()
}

#[test]
fn an_uploaded_dictionary_joins_the_catalog_and_is_followed_without_being_activated() {
    let mut c = catalog(&[("a.json", "image-A", Some("aaaaaaaa"))]);
    let info = c.control.stage_catalog(&identified("image-U", Some("dddddddd")), None).unwrap();
    assert_eq!(info.identity.as_deref(), Some("dddddddd"));
    let status = c.control.status();
    assert_eq!((status.generation, status.selection), (0, Some("auto")));

    let lines = c.identity_line("dddddddd");
    assert!(contains(&lines, "uploaded #") && contains(&lines, "switched to it"), "{lines:?}");
    let status = c.control.status();
    assert_eq!(status.dictionary.unwrap().dictionary_id, info.dictionary_id);
    assert_eq!(status.active_index, None, "an uploaded dictionary is not a configured entry");
    assert!(c.decoded().iter().any(|l| l.ends_with("image-U")));
    // The configured dictionary is still in the catalog: the device can go back to it.
    assert!(contains(&c.identity_line("aaaaaaaa"), "a.json; switched to it, generation 2"));
    std::fs::remove_dir_all(c.dir).ok();
}

#[test]
fn an_identity_can_be_given_for_a_dictionary_that_has_no_field() {
    let mut c = catalog(&[("a.json", "image-A", Some("aaaaaaaa"))]);
    let json = identified("image-N", None);
    let info = c.control.stage_catalog(&json, Some("eeeeeeee")).unwrap();
    assert_eq!(info.identity.as_deref(), Some("eeeeeeee"));
    assert!(contains(&c.identity_line("eeeeeeee"), "switched to it"));
    // Staging the same bytes again with the same identity changes nothing and is not a conflict.
    assert!(c.control.stage_catalog(&json, Some("eeeeeeee")).is_ok());
    std::fs::remove_dir_all(c.dir).ok();
}

#[test]
fn giving_an_identity_to_the_active_dictionary_updates_it_everywhere_and_it_stays_active() {
    let mut c = catalog(&[("a.json", "image-A", None), ("b.json", "image-B", Some("bbbbbbbb"))]);
    assert!(c.control.status().dictionary.unwrap().identity.is_none());
    c.control.stage_catalog(&identified("image-A", None), Some("aaaaaaaa")).unwrap();
    let status = c.control.status();
    assert_eq!(status.dictionary.unwrap().identity.as_deref(), Some("aaaaaaaa"));
    assert_eq!(status.configured[0].dictionary.as_ref().unwrap().identity.as_deref(), Some("aaaaaaaa"));
    assert!(contains(&c.identity_line("aaaaaaaa"), "already active"));
    assert_eq!(c.control.status().generation, 0);
    std::fs::remove_dir_all(c.dir).ok();
}

#[test]
fn staging_refuses_a_bad_or_conflicting_identity_and_leaves_the_catalog_alone() {
    let c = catalog(&[("a.json", "image-A", Some("aaaaaaaa"))]);
    let before = staged_count(&c);
    let stage = |json: String, identity: Option<&str>| c.control.stage_catalog(&json, identity);
    // The same identity on different content.
    let err = stage(identified("image-X", Some("aaaaaaaa")), None).unwrap_err();
    assert!(err.contains("already carried"), "{err}");
    let err = stage(identified("image-Y", None), Some("aaaaaaaa")).unwrap_err();
    assert!(err.contains("already carried"), "{err}");
    // An identity that disagrees with the dictionary's own.
    let err = stage(identified("image-Z", Some("zzzzzzzz")), Some("yyyyyyyy")).unwrap_err();
    assert!(err.contains("differs"), "{err}");
    // Empty and overlong.
    assert!(stage(identified("image-E", None), Some("")).is_err());
    assert!(stage(identified("image-L", None), Some(&"x".repeat(1025))).is_err());
    assert_eq!(staged_count(&c), before, "a refused dictionary must not stay staged");
    std::fs::remove_dir_all(c.dir).ok();
}

#[test]
fn an_identity_needs_parser_identity_to_mean_anything() {
    let (dir, manager) = setup();
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("only.json");
    std::fs::write(&path, dictionary("image-A")).unwrap();
    let config = ParserConfig {
        parser_type: "zephyr-dict".into(),
        database: Some(path.display().to_string().into()),
        ..Default::default()
    };
    let (control, _runtime) = DictionaryControl::new("UART_A", &config, manager).unwrap();
    assert!(control.stage_catalog(&dictionary("image-B"), Some("bbbbbbbb")).unwrap_err().contains("not configured"));
    // Without an identity, staging is as it always was.
    assert!(control.stage_catalog(&dictionary("image-B"), None).unwrap().identity.is_none());
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn an_armed_matcher_goes_first_and_the_catalog_resumes_when_it_is_done() {
    let mut c = catalog(&[("a.json", "image-A", Some("aaaaaaaa")), ("b.json", "image-B", Some("bbbbbbbb"))]);
    let control = c.control.clone();
    let json = identified("image-C", None);
    let task = tokio::spawn(async move { control.stage_with_regex(&json, Some("^RAW-READY:C$")).await });
    apply(&mut c.runtime, &mut c.parser, &mut c.config, task).await.unwrap();
    assert!(c.control.status().armed.is_some());

    // While armed, an identity line is only text: the catalog waits.
    let lines = c.identity_line("bbbbbbbb");
    assert!(!contains(&lines, "firmware identity"), "{lines:?}");
    assert_eq!(c.control.status().generation, 0);

    // The armed line fires, the matcher is gone, and the catalog follows again.
    let lines = c.feed(b"\r\nRAW-READY:C\r\n");
    assert!(contains(&lines, "auto-activated by raw UART anchor"), "{lines:?}");
    assert!(c.control.status().armed.is_none());
    assert!(contains(&c.identity_line("bbbbbbbb"), "switched to it"));
    std::fs::remove_dir_all(c.dir).ok();
}
