use super::anchors::apply;
use super::*;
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
    Catalog {
        dir,
        control,
        runtime,
        parser,
        config,
    }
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
    assert!(
        contains(&lines, "@@ID:bbbbbbbb"),
        "the raw line stays visible: {lines:?}"
    );
    assert!(
        contains(&lines, "→ ") && contains(&lines, "b.json; switched to it, generation 1"),
        "{lines:?}"
    );
    let status = c.control.status();
    assert_eq!((status.generation, status.active_index), (1, Some(1)));
    let seen = status.identity.unwrap();
    assert_eq!(seen.last_seen.as_deref(), Some("bbbbbbbb"));
    assert_eq!(
        seen.matched_dictionary_id,
        status.dictionary.map(|d| d.dictionary_id)
    );
    assert!(c.decoded().iter().any(|l| l.ends_with("image-B")));
    std::fs::remove_dir_all(c.dir).ok();
}

#[test]
fn the_identity_of_the_active_dictionary_changes_nothing_but_is_still_reported() {
    let mut c = catalog(&[
        ("a.json", "image-A", Some("aaaaaaaa")),
        ("b.json", "image-B", Some("bbbbbbbb")),
    ]);
    let lines = c.identity_line("aaaaaaaa");
    assert!(
        contains(&lines, "already active") && contains(&lines, "@@ID:aaaaaaaa"),
        "{lines:?}"
    );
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
    assert!(
        contains(&lines, "not in the catalog") && contains(&lines, "keeping"),
        "{lines:?}"
    );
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
    let mut c = catalog(&[
        ("a.json", "image-A", None),
        ("b.json", "image-B", Some("bbbbbbbb")),
    ]);
    assert!(contains(&c.identity_line("aaaaaaaa"), "not in the catalog"));
    assert!(c.control.status().configured[0]
        .dictionary
        .as_ref()
        .unwrap()
        .identity
        .is_none());
    std::fs::remove_dir_all(c.dir).ok();
}

#[test]
fn a_line_that_does_not_fit_the_regex_or_is_not_a_whole_line_is_ordinary_text() {
    let mut c = catalog(&[
        ("a.json", "image-A", Some("aaaaaaaa")),
        ("b.json", "image-B", Some("bbbbbbbb")),
    ]);
    let lines = c.feed(b"\r\n@@ID:bbbbbbbb extra\r\nnote @@ID:bbbbbbbb\r\n");
    assert!(!contains(&lines, "firmware identity"), "{lines:?}");
    assert_eq!(c.control.status().generation, 0);
    std::fs::remove_dir_all(c.dir).ok();
}

#[test]
fn an_identity_split_over_reads_still_matches() {
    let mut c = catalog(&[
        ("a.json", "image-A", Some("aaaaaaaa")),
        ("b.json", "image-B", Some("bbbbbbbb")),
    ]);
    c.feed(b"\r\n@@ID:bb");
    let lines = c.feed(b"bbbbbb\r\n");
    assert!(contains(&lines, "switched to it"), "{lines:?}");
    std::fs::remove_dir_all(c.dir).ok();
}

#[tokio::test]
async fn pinning_stops_following_the_device_and_auto_returns_to_it() {
    let mut c = catalog(&[
        ("a.json", "image-A", Some("aaaaaaaa")),
        ("b.json", "image-B", Some("bbbbbbbb")),
    ]);
    let id_a = c.control.status().configured[0]
        .dictionary
        .clone()
        .unwrap()
        .dictionary_id;
    let id_b = c.control.status().configured[1]
        .dictionary
        .clone()
        .unwrap()
        .dictionary_id;

    // The device runs B, the user pins A.
    c.identity_line("bbbbbbbb");
    let control = c.control.clone();
    let task = tokio::spawn(async move {
        control
            .activate_configured(&id_a, "zephyr-dict", 1, Some(0))
            .await
    });
    let status = apply(&mut c.runtime, &mut c.parser, &mut c.config, task)
        .await
        .unwrap();
    assert_eq!((status.selection, status.generation), (Some("pinned"), 2));

    // A pinned choice is not overridden, but the identity is still reported and recorded,
    // even a new one, so that Back to auto knows what the device runs now.
    let lines = c.identity_line("bbbbbbbb");
    assert!(contains(&lines, "pinned, not switching"), "{lines:?}");
    assert!(contains(
        &c.identity_line("cccccccc"),
        "pinned, not switching"
    ));
    assert_eq!(c.control.status().generation, 2);
    assert_eq!(
        c.control.status().identity.unwrap().last_seen.as_deref(),
        Some("cccccccc")
    );
    c.identity_line("bbbbbbbb");

    // Auto: the last identity seen was B's, so it goes back to B at once.
    let control = c.control.clone();
    let task = tokio::spawn(async move { control.auto(2).await });
    let status = apply(&mut c.runtime, &mut c.parser, &mut c.config, task)
        .await
        .unwrap();
    assert_eq!(status.selection, Some("auto"));
    assert_eq!(status.dictionary.unwrap().dictionary_id, id_b);
    assert!(c.decoded().iter().any(|l| l.ends_with("image-B")));
    std::fs::remove_dir_all(c.dir).ok();
}

#[test]
fn auto_needs_an_identity_and_reload_does_not_apply_in_auto() {
    let c = catalog(&[("a.json", "image-A", Some("aaaaaaaa"))]);
    let reload = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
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
    assert!(reload
        .block_on(control.auto(0))
        .unwrap_err()
        .contains("not configured"));
    std::fs::remove_dir_all(dir).ok();
    std::fs::remove_dir_all(c.dir).ok();
}

#[test]
fn the_history_records_the_identity_switch() {
    let mut c = catalog(&[
        ("a.json", "image-A", Some("aaaaaaaa")),
        ("b.json", "image-B", Some("bbbbbbbb")),
    ]);
    c.identity_line("bbbbbbbb");
    let history = std::fs::read_dir(c.dir.join("dictionaries"))
        .unwrap()
        .filter_map(Result::ok)
        .find(|e| e.file_name().to_string_lossy().ends_with("-changes.jsonl"))
        .unwrap();
    let event: serde_json::Value = serde_json::from_str(
        std::fs::read_to_string(history.path())
            .unwrap()
            .lines()
            .last()
            .unwrap(),
    )
    .unwrap();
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
    let info = c
        .control
        .stage_catalog(&identified("image-U", Some("dddddddd")), None)
        .unwrap();
    assert_eq!(info.identity.as_deref(), Some("dddddddd"));
    let status = c.control.status();
    assert_eq!((status.generation, status.selection), (0, Some("auto")));

    let lines = c.identity_line("dddddddd");
    assert!(
        contains(&lines, "uploaded #") && contains(&lines, "switched to it"),
        "{lines:?}"
    );
    let status = c.control.status();
    assert_eq!(status.dictionary.unwrap().dictionary_id, info.dictionary_id);
    assert_eq!(
        status.active_index, None,
        "an uploaded dictionary is not a configured entry"
    );
    assert!(c.decoded().iter().any(|l| l.ends_with("image-U")));
    // The configured dictionary is still in the catalog: the device can go back to it.
    assert!(contains(
        &c.identity_line("aaaaaaaa"),
        "a.json; switched to it, generation 2"
    ));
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
    let mut c = catalog(&[
        ("a.json", "image-A", None),
        ("b.json", "image-B", Some("bbbbbbbb")),
    ]);
    assert!(c.control.status().dictionary.unwrap().identity.is_none());
    c.control
        .stage_catalog(&identified("image-A", None), Some("aaaaaaaa"))
        .unwrap();
    let status = c.control.status();
    assert_eq!(
        status.dictionary.unwrap().identity.as_deref(),
        Some("aaaaaaaa")
    );
    assert_eq!(
        status.configured[0]
            .dictionary
            .as_ref()
            .unwrap()
            .identity
            .as_deref(),
        Some("aaaaaaaa")
    );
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
    assert_eq!(
        staged_count(&c),
        before,
        "a refused dictionary must not stay staged"
    );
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
    assert!(control
        .stage_catalog(&dictionary("image-B"), Some("bbbbbbbb"))
        .unwrap_err()
        .contains("not configured"));
    // Without an identity, staging is as it always was.
    assert!(control
        .stage_catalog(&dictionary("image-B"), None)
        .unwrap()
        .identity
        .is_none());
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn an_armed_matcher_goes_first_and_the_catalog_resumes_when_it_is_done() {
    let mut c = catalog(&[
        ("a.json", "image-A", Some("aaaaaaaa")),
        ("b.json", "image-B", Some("bbbbbbbb")),
    ]);
    let control = c.control.clone();
    let json = identified("image-C", None);
    let task =
        tokio::spawn(async move { control.stage_with_regex(&json, Some("^RAW-READY:C$")).await });
    apply(&mut c.runtime, &mut c.parser, &mut c.config, task)
        .await
        .unwrap();
    assert!(c.control.status().armed.is_some());

    // While armed, an identity line is only text: the catalog waits.
    let lines = c.identity_line("bbbbbbbb");
    assert!(!contains(&lines, "firmware identity"), "{lines:?}");
    assert_eq!(c.control.status().generation, 0);

    // The armed line fires, the matcher is gone, and the catalog follows again.
    let lines = c.feed(b"\r\nRAW-READY:C\r\n");
    assert!(
        contains(&lines, "auto-activated by raw UART anchor"),
        "{lines:?}"
    );
    assert!(c.control.status().armed.is_none());
    assert!(contains(&c.identity_line("bbbbbbbb"), "switched to it"));
    std::fs::remove_dir_all(c.dir).ok();
}

// ---- a folder: listed, loaded when needed, scanned again ----

fn write_build(dir: &std::path::Path, file: &str, message: &str, identity: &str, age_secs: u64) {
    let path = dir.join(format!("log_dictionary_{file}"));
    std::fs::write(&path, identified(message, Some(identity))).unwrap();
    let when = std::time::SystemTime::now() - Duration::from_secs(age_secs);
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(when)
        .unwrap();
}

/// A folder source like the loader would make it: the files newest first, `database_folder` set.
fn folder(builds: &[(&str, &str, &str, u64)], with_identity: bool) -> Catalog {
    let (dir, manager) = setup();
    std::fs::create_dir_all(&dir).unwrap();
    for (file, message, identity, age) in builds {
        write_build(&dir, file, message, identity, *age);
    }
    let config = ParserConfig {
        parser_type: "zephyr-dict".into(),
        database: Some(DictionaryPaths::Multiple(
            crate::config::paths::discover_dictionaries(&dir).unwrap(),
        )),
        database_folder: Some(dir.display().to_string()),
        identity: with_identity.then(|| IdentityConfig {
            line_regex: REGEX.into(),
            db_field: "fw_id".into(),
        }),
        ..Default::default()
    };
    let (control, runtime) = DictionaryControl::new("UART_A", &config, manager).unwrap();
    let config = runtime.current_config(config).unwrap();
    let parser = create_parser(&config);
    Catalog {
        dir,
        control,
        runtime,
        parser,
        config,
    }
}

fn names(c: &Catalog) -> Vec<(String, bool)> {
    c.control
        .status()
        .configured
        .iter()
        .map(|r| {
            (
                r.path
                    .rsplit('/')
                    .next()
                    .unwrap()
                    .trim_start_matches("log_dictionary_")
                    .to_string(),
                r.superseded,
            )
        })
        .collect()
}

#[test]
fn a_folder_loads_only_the_dictionary_that_is_in_use() {
    let mut c = folder(
        &[
            ("new.json", "image-N", "c1c1c1c1", 10),
            ("old.json", "image-O", "d2d2d2d2", 99),
            ("older.json", "image-R", "e3e3e3e3", 999),
        ],
        true,
    );
    assert_eq!(
        names(&c).iter().map(|n| n.0.as_str()).collect::<Vec<_>>(),
        ["new.json", "old.json", "older.json"]
    );
    // All three are listed with their identity, but only the active one is in memory.
    assert!(c.control.status().configured.iter().all(|r| r
        .dictionary
        .as_ref()
        .unwrap()
        .identity
        .is_some()));
    assert_eq!(staged_count(&c), 1);

    let lines = c.identity_line("d2d2d2d2");
    assert!(contains(&lines, "old.json; switched to it"), "{lines:?}");
    assert!(c.decoded().iter().any(|l| l.ends_with("image-O")));
    assert!(contains(
        &c.identity_line("e3e3e3e3"),
        "older.json; switched to it"
    ));
    assert_eq!(
        staged_count(&c),
        1,
        "the dictionaries the device moved on from are freed"
    );
    // A freed dictionary is loaded again from its snapshot or file.
    assert!(contains(
        &c.identity_line("c1c1c1c1"),
        "new.json; switched to it"
    ));
    assert!(c.decoded().iter().any(|l| l.ends_with("image-N")));
    std::fs::remove_dir_all(c.dir).ok();
}

#[test]
fn a_build_added_to_the_folder_is_followed_at_once_without_a_restart() {
    let mut c = folder(&[("a.json", "image-A", "aaaaaaaa", 100)], true);
    assert!(
        !c.control.rescan().unwrap(),
        "nothing changed: no work, no change"
    );
    write_build(&c.dir, "b.json", "image-B", "bbbbbbbb", 1);

    // The identity of a build the last scan did not know: the scan runs on the spot, and the very
    // next record already decodes with the new dictionary.
    let lines = c.identity_line("bbbbbbbb");
    assert!(
        contains(&lines, "b.json; switched to it, generation 1"),
        "{lines:?}"
    );
    assert!(c.decoded().iter().any(|l| l.ends_with("image-B")));
    assert_eq!(
        names(&c).iter().map(|n| n.0.as_str()).collect::<Vec<_>>(),
        ["b.json", "a.json"]
    );
    assert_eq!(c.control.status().active_index, Some(0));
    std::fs::remove_dir_all(c.dir).ok();
}

#[test]
fn a_list_does_not_pick_up_files_it_was_not_given() {
    let mut c = catalog(&[("a.json", "image-A", Some("aaaaaaaa"))]);
    write_build(&c.dir, "b.json", "image-B", "bbbbbbbb", 1);
    assert!(contains(&c.identity_line("bbbbbbbb"), "not in the catalog"));
    std::fs::remove_dir_all(c.dir).ok();
}

#[test]
fn an_overwritten_file_is_read_again_when_the_device_runs_the_new_build() {
    let mut c = catalog(&[("a.json", "image-A", Some("aaaaaaaa"))]);
    std::fs::write(
        c.dir.join("a.json"),
        identified("image-B", Some("bbbbbbbb")),
    )
    .unwrap();
    let lines = c.identity_line("bbbbbbbb");
    assert!(contains(&lines, "switched to it"), "{lines:?}");
    assert!(c.decoded().iter().any(|l| l.ends_with("image-B")));
    // The device may reboot into the old build again: it is still in the catalog.
    assert!(contains(&c.identity_line("aaaaaaaa"), "switched to it"));
    std::fs::remove_dir_all(c.dir).ok();
}

#[test]
fn an_overwritten_file_keeps_its_old_dictionary_while_the_device_runs_it() {
    let mut c = folder(&[("app.json", "image-1", "11111111", 100)], true);
    assert!(c.decoded().iter().any(|l| l.ends_with("image-1")));
    // A rebuild overwrites the file in place.
    write_build(&c.dir, "app.json", "image-2", "22222222", 1);
    assert!(c.control.rescan().unwrap());
    assert_eq!(
        names(&c),
        [
            ("app.json".to_string(), false),
            ("app.json".to_string(), true)
        ]
    );
    assert!(c
        .control
        .status()
        .configured
        .iter()
        .all(|r| !r.changed_on_disk));
    let status = c.control.status();
    assert_eq!(
        status.active_index,
        Some(1),
        "the active one is the superseded entry"
    );
    // The device still runs the old build, which stays active and decodes.
    assert!(contains(&c.identity_line("11111111"), "already active"));
    assert!(c.decoded().iter().any(|l| l.ends_with("image-1")));
    // The new build, then back to the old one although the file no longer holds it.
    assert!(contains(&c.identity_line("22222222"), "switched to it"));
    assert!(c.decoded().iter().any(|l| l.ends_with("image-2")));
    assert!(contains(&c.identity_line("11111111"), "switched to it"));
    assert!(c.decoded().iter().any(|l| l.ends_with("image-1")));
    std::fs::remove_dir_all(c.dir).ok();
}

#[test]
fn a_build_that_was_never_loaded_is_replaced_when_overwritten_and_dropped_when_deleted() {
    let mut c = folder(
        &[
            ("a.json", "image-A", "aaaaaaaa", 10),
            ("b.json", "image-B", "bbbbbbbb", 100),
        ],
        true,
    );
    // a.json is active, so it was loaded; b.json was only listed.
    write_build(&c.dir, "b.json", "image-B2", "b2b2b2b2", 1);
    assert!(c.control.rescan().unwrap());
    assert_eq!(
        names(&c).len(),
        2,
        "nothing of the old b.json is left to keep: {:?}",
        names(&c)
    );
    assert!(contains(&c.identity_line("bbbbbbbb"), "not in the catalog"));

    std::fs::remove_file(c.dir.join("log_dictionary_b.json")).unwrap();
    assert!(c.control.rescan().unwrap());
    assert_eq!(names(&c), [("a.json".to_string(), false)]);

    // The active dictionary is kept after its file is gone: the device still runs it.
    std::fs::remove_file(c.dir.join("log_dictionary_a.json")).unwrap();
    assert!(c.control.rescan().unwrap());
    assert_eq!(names(&c), [("a.json".to_string(), true)]);
    assert!(c.decoded().iter().any(|l| l.ends_with("image-A")));
    std::fs::remove_dir_all(c.dir).ok();
}

#[test]
fn a_touched_file_is_the_same_build_and_a_broken_one_is_listed_with_its_error() {
    let c = folder(&[("a.json", "image-A", "aaaaaaaa", 100)], true);
    let json = std::fs::read(c.dir.join("log_dictionary_a.json")).unwrap();
    std::fs::write(c.dir.join("log_dictionary_a.json"), &json).unwrap(); // same bytes, new stamp
    c.control.rescan().unwrap();
    assert_eq!(names(&c), [("a.json".to_string(), false)]);
    std::fs::write(c.dir.join("log_dictionary_broken.json"), "{").unwrap();
    std::fs::write(c.dir.join("notes.json"), "{}").unwrap(); // not a log_dictionary*.json
    assert!(c.control.rescan().unwrap());
    let status = c.control.status();
    assert_eq!(
        status.configured.len(),
        2,
        "only log_dictionary*.json joins the catalog"
    );
    let broken = status
        .configured
        .iter()
        .find(|r| r.path.ends_with("broken.json"))
        .unwrap();
    assert!(broken.dictionary.is_none() && broken.error.is_some());
    std::fs::remove_dir_all(c.dir).ok();
}

#[tokio::test]
async fn reload_follows_the_newer_build_of_a_file_that_was_overwritten() {
    let mut c = folder(&[("app.json", "image-1", "11111111", 100)], false);
    write_build(&c.dir, "app.json", "image-2", "22222222", 1);
    assert!(c.control.rescan().unwrap());
    let control = c.control.clone();
    let task = tokio::spawn(async move { control.reload(0).await });
    let outcome = apply(&mut c.runtime, &mut c.parser, &mut c.config, task)
        .await
        .unwrap();
    assert!(outcome.reloaded);
    assert!(c.decoded().iter().any(|l| l.ends_with("image-2")));
    let status = c.control.status();
    assert_eq!(
        status.dictionary.unwrap().dictionary_id,
        outcome.dictionary.dictionary_id
    );
    std::fs::remove_dir_all(c.dir).ok();
}

#[test]
fn the_background_scan_leaves_a_file_that_is_still_being_written_for_the_next_scan() {
    let c = folder(&[("a.json", "image-A", "aaaaaaaa", 100)], true);
    write_build(&c.dir, "b.json", "image-B", "bbbbbbbb", 0); // modified just now
    assert!(!c.control.rescan_settled(Duration::from_secs(3600)).unwrap());
    assert_eq!(names(&c).len(), 1);
    assert!(
        c.control.rescan().unwrap(),
        "a scan that does not wait lists it at once"
    );
    assert_eq!(names(&c).len(), 2);
    std::fs::remove_dir_all(c.dir).ok();
}

fn row(path: &str) -> ConfiguredDictionary {
    ConfiguredDictionary {
        path: path.into(),
        dictionary: None,
        error: None,
        changed_on_disk: false,
        matches_device: false,
        superseded: false,
        built_at: None,
        stamp: None,
    }
}

#[test]
fn builds_with_the_same_file_and_folder_name_are_told_apart_in_the_log_lines() {
    // The layout of real build outputs: the folder above zephyr is the app, `gwl`, in both.
    let all: Vec<_> = [
        "/ws/build_output/lnk121_inside@52-9205/gwl/zephyr/log_dictionary.json",
        "/ws/build_output/gwl_rfid@52-9201/nrf5340/cpuapp/gwl/zephyr/log_dictionary.json",
        "/ws/build_output/inside-6062/zephyr/log_dictionary.json",
    ]
    .iter()
    .map(|p| row(p))
    .collect();
    let labels: Vec<_> = all.iter().map(|r| entry_label(&r.path, &all)).collect();
    assert_eq!(
        labels,
        ["lnk121_inside@52-9205/gwl", "cpuapp/gwl", "inside-6062"]
    );
    // Different file names are the name; one file is one entry however many builds it held.
    let named = [row("/x/a.json"), row("/x/b.json")];
    assert_eq!(entry_label("/x/a.json", &named), "a.json");
    let twice = [
        row("/x/zephyr/log_dictionary.json"),
        row("/x/zephyr/log_dictionary.json"),
        row("/y/log_dictionary.json"),
    ];
    assert_eq!(entry_label("/x/zephyr/log_dictionary.json", &twice), "x");
    assert_eq!(entry_label("/only.json", &[row("/only.json")]), "only.json");
}

// ---- review findings: each of these left the user with a wrong dictionary ----

#[test]
fn every_identity_line_in_one_read_is_followed_and_a_split_one_is_kept_for_the_next_read() {
    let mut c = catalog(&[
        ("a.json", "image-A", Some("aaaaaaaa")),
        ("b.json", "image-B", Some("bbbbbbbb")),
    ]);
    let mut read = b"\r\n@@ID:aaaaaaaa\r\n@@ID:bbbbbbbb\r\n".to_vec();
    read.extend(record());
    let lines = c.feed(&read);
    assert!(
        contains(&lines, "already active") && contains(&lines, "switched to it"),
        "{lines:?}"
    );
    let status = c.control.status();
    assert_eq!(
        (
            status.generation,
            status
                .identity
                .unwrap()
                .last_seen
                .as_deref()
                .map(str::to_string)
        ),
        (1, Some("bbbbbbbb".into()))
    );
    assert!(
        lines.iter().any(|l| l.ends_with("image-B")),
        "the record behind the markers decodes with B"
    );

    // The second line starts in this read and ends in the next one.
    let mut c = catalog(&[
        ("a.json", "image-A", Some("aaaaaaaa")),
        ("b.json", "image-B", Some("bbbbbbbb")),
    ]);
    c.feed(b"\r\n@@ID:aaaaaaaa\r\n@@ID:bb");
    let mut rest = b"bbbbbb\r\n".to_vec();
    rest.extend(record());
    let lines = c.feed(&rest);
    assert!(contains(&lines, "switched to it"), "{lines:?}");
    assert!(lines.iter().any(|l| l.ends_with("image-B")));
    std::fs::remove_dir_all(c.dir).ok();
}

#[tokio::test]
async fn an_identity_line_right_behind_an_armed_one_is_seen() {
    let mut c = catalog(&[
        ("a.json", "image-A", Some("aaaaaaaa")),
        ("b.json", "image-B", Some("bbbbbbbb")),
    ]);
    let control = c.control.clone();
    let json = identified("image-C", None);
    let task =
        tokio::spawn(async move { control.stage_with_regex(&json, Some("^RAW-READY:C$")).await });
    apply(&mut c.runtime, &mut c.parser, &mut c.config, task)
        .await
        .unwrap();
    // The armed line and an identity line arrive in one read.
    let lines = c.feed(b"\r\nRAW-READY:C\r\n@@ID:bbbbbbbb\r\n");
    assert!(
        contains(&lines, "auto-activated by raw UART anchor")
            && contains(&lines, "switched to it, generation 2"),
        "{lines:?}"
    );
    std::fs::remove_dir_all(c.dir).ok();
}

#[tokio::test]
async fn back_to_auto_looks_the_identity_up_again_and_keeps_the_dictionary_when_it_is_ambiguous() {
    let mut c = folder(
        &[
            ("a.json", "image-A", "aaaaaaaa", 10),
            ("b.json", "image-B", "bbbbbbbb", 100),
        ],
        true,
    );
    let id_a = c.control.status().configured[0]
        .dictionary
        .clone()
        .unwrap()
        .dictionary_id;
    c.identity_line("bbbbbbbb"); // the device runs B
    let control = c.control.clone();
    let task = tokio::spawn(async move {
        control
            .activate_configured(&id_a, "zephyr-dict", 1, Some(0))
            .await
    });
    apply(&mut c.runtime, &mut c.parser, &mut c.config, task)
        .await
        .unwrap(); // the user pins A
    write_build(&c.dir, "b2.json", "image-B2", "bbbbbbbb", 1); // another dictionary now claims B's identity
    assert!(c.control.rescan().unwrap());
    assert_eq!(c.control.carriers("bbbbbbbb").len(), 2);

    let generation = c.control.status().generation;
    let control = c.control.clone();
    let task = tokio::spawn(async move { control.auto(generation).await });
    let status = apply_or_skip(&mut c, task).await.unwrap();
    assert_eq!(
        (status.selection, status.generation),
        (Some("auto"), generation),
        "nothing was chosen for the device"
    );
    assert_eq!(
        status.dictionary.unwrap().build_id,
        Some(serde_json::json!("image-A"))
    );
    assert!(status.identity.unwrap().matched_dictionary_id.is_none());
    std::fs::remove_dir_all(c.dir).ok();
}

/// Await a control call that may or may not need the receive path to apply an update.
async fn apply_or_skip<T: Send + 'static>(c: &mut Catalog, task: tokio::task::JoinHandle<T>) -> T {
    let deadline = Instant::now() + Duration::from_millis(500);
    while !task.is_finished() && Instant::now() < deadline {
        if !c.runtime.updates.is_empty() {
            let (result, ack, _) = c.runtime.apply_next(&mut c.parser, &mut c.config).unwrap();
            let _ = ack.send(result);
        }
        tokio::task::yield_now().await;
    }
    task.await.unwrap()
}

#[tokio::test]
async fn back_to_auto_finds_a_build_that_appeared_after_the_identity_was_seen() {
    let mut c = folder(&[("a.json", "image-A", "aaaaaaaa", 10)], true);
    c.identity_line("cccccccc"); // unknown: the device runs a build nobody listed
    let id_a = c.control.status().configured[0]
        .dictionary
        .clone()
        .unwrap()
        .dictionary_id;
    c.control.set_selection(false);
    write_build(&c.dir, "c.json", "image-C", "cccccccc", 1);
    let generation = c.control.status().generation;
    let control = c.control.clone();
    let task = tokio::spawn(async move { control.auto(generation).await });
    let status = apply_or_skip(&mut c, task).await.unwrap();
    assert_ne!(status.dictionary.as_ref().unwrap().dictionary_id, id_a);
    assert_eq!(
        status.dictionary.unwrap().build_id,
        Some(serde_json::json!("image-C"))
    );
    std::fs::remove_dir_all(c.dir).ok();
}

#[tokio::test]
async fn a_stale_confirmation_of_the_active_dictionary_does_not_take_the_source_out_of_auto() {
    let mut c = catalog(&[
        ("a.json", "image-A", Some("aaaaaaaa")),
        ("b.json", "image-B", Some("bbbbbbbb")),
    ]);
    c.identity_line("bbbbbbbb"); // generation 1, the device runs B, Auto
    let id_b = c.control.status().dictionary.unwrap().dictionary_id;

    // Naming generation 0 is stale: still accepted as a confirmation, but the mode is not changed.
    let (control, id) = (c.control.clone(), id_b.clone());
    let task = tokio::spawn(async move { control.activate(&id, "zephyr-dict", 0).await });
    let status = apply(&mut c.runtime, &mut c.parser, &mut c.config, task)
        .await
        .unwrap();
    assert_eq!((status.selection, status.generation), (Some("auto"), 1));
    assert!(
        contains(&c.identity_line("aaaaaaaa"), "switched to it"),
        "Auto still follows the device"
    );

    // Naming the current generation is a real choice.
    let id_a = c.control.status().dictionary.unwrap().dictionary_id;
    let (control, id) = (c.control.clone(), id_a);
    let task = tokio::spawn(async move { control.activate(&id, "zephyr-dict", 2).await });
    let status = apply(&mut c.runtime, &mut c.parser, &mut c.config, task).await;
    assert_eq!(status.unwrap().selection, Some("pinned"));
    std::fs::remove_dir_all(c.dir).ok();
}

#[tokio::test]
async fn a_stale_confirmation_does_not_cut_an_identity_marker_in_flight() {
    let mut c = catalog(&[
        ("a.json", "image-A", Some("aaaaaaaa")),
        ("b.json", "image-B", Some("bbbbbbbb")),
    ]);
    c.identity_line("bbbbbbbb"); // generation 1, B active, Auto
    let id_b = c.control.status().dictionary.unwrap().dictionary_id;
    c.feed(b"\r\n@@ID:"); // the marker starts...

    let (control, id) = (c.control.clone(), id_b);
    let task = tokio::spawn(async move { control.activate(&id, "zephyr-dict", 0).await });
    apply(&mut c.runtime, &mut c.parser, &mut c.config, task)
        .await
        .unwrap();

    let lines = c.feed(b"aaaaaaaa\r\n"); // ...and ends after the stale confirmation
    assert!(contains(&lines, "switched to it"), "{lines:?}");
    assert_eq!(
        c.control.status().identity.unwrap().last_seen.as_deref(),
        Some("aaaaaaaa")
    );
    std::fs::remove_dir_all(c.dir).ok();
}

#[test]
fn the_entry_that_carries_the_identity_the_device_sent_says_so() {
    let mut c = catalog(&[
        ("a.json", "image-A", Some("aaaaaaaa")),
        ("b.json", "image-B", Some("bbbbbbbb")),
    ]);
    assert!(
        c.control
            .status()
            .configured
            .iter()
            .all(|e| !e.matches_device),
        "nothing seen yet"
    );
    c.identity_line("bbbbbbbb");
    let flags: Vec<bool> = c
        .control
        .status()
        .configured
        .iter()
        .map(|e| e.matches_device)
        .collect();
    assert_eq!(flags, [false, true]);
    // Seen again for the one that is already active: the flag does not wait for a switch.
    c.identity_line("aaaaaaaa");
    let flags: Vec<bool> = c
        .control
        .status()
        .configured
        .iter()
        .map(|e| e.matches_device)
        .collect();
    assert_eq!(flags, [true, false]);
    std::fs::remove_dir_all(c.dir).ok();
}

#[test]
fn looking_up_an_identity_never_holds_the_staged_lock_while_it_waits_for_the_status_lock() {
    // reload() takes the status lock and then the staged lock; the receive path must not take them
    // the other way round, or a marker that arrives during a reload deadlocks the source.
    let c = catalog(&[("a.json", "image-A", Some("aaaaaaaa"))]);
    let status_lock = c.control.status.lock().unwrap();
    let control = c.control.clone();
    let lookup = std::thread::spawn(move || control.carriers("aaaaaaaa"));
    std::thread::sleep(Duration::from_millis(150)); // the lookup is now blocked on the status lock
    assert!(
        c.control.staged.try_lock().is_ok(),
        "carriers() must not hold `staged` while it waits"
    );
    drop(status_lock);
    assert_eq!(lookup.join().unwrap().len(), 1);
    std::fs::remove_dir_all(c.dir).ok();
}

#[test]
fn a_record_ending_in_text_at_a_line_start_is_decoded_during_silence() {
    let mut c = catalog(&[("a.json", "image-A", Some("aaaaaaaa"))]);
    let mut bytes = record();
    bytes[4] = 4; // 4 bytes of hexdump, ending in "\nABC": ABC looks like a marker start
    bytes.extend(b"\nABC");
    let mut lines = c.feed(&bytes);
    for secs in [1, 2, 6] {
        lines.extend(
            c.runtime
                .on_idle(&mut c.parser, std::time::Duration::from_secs(secs)),
        );
    }
    assert!(contains(&lines, "image-A"), "record lost: {lines:?}");
    assert!(!contains(&lines, "abandoned"), "{lines:?}");
    // The marker after the silence is still found.
    assert!(contains(&c.identity_line("aaaaaaaa"), "already active"));
    std::fs::remove_dir_all(c.dir).ok();
}

#[tokio::test]
async fn reload_before_a_rescan_keeps_the_replaced_build_for_a_rollback() {
    let mut c = folder(&[("app.json", "image-1", "11111111", 100)], true);
    c.control.set_selection(false); // pinned: reload applies
    write_build(&c.dir, "app.json", "image-2", "22222222", 0);
    let control = c.control.clone();
    let task = tokio::spawn(async move { control.reload(0).await });
    let outcome = apply(&mut c.runtime, &mut c.parser, &mut c.config, task)
        .await
        .unwrap();
    assert!(outcome.reloaded);
    c.control.set_selection(true);
    // The device still runs the build that was replaced.
    let lines = c.identity_line("11111111");
    assert!(contains(&lines, "switched to it"), "{lines:?}");
    assert!(c.decoded().iter().any(|l| l.ends_with("image-1")));
    std::fs::remove_dir_all(c.dir).ok();
}

#[test]
fn a_rollback_to_an_old_build_still_works_after_the_session_rotates() {
    let mut c = folder(
        &[
            ("a.json", "image-A", "aaaaaaaa", 100),
            ("b.json", "image-B", "bbbbbbbb", 50),
        ],
        true,
    );
    c.identity_line("aaaaaaaa");
    c.identity_line("bbbbbbbb");
    // A is overwritten by another build: the scan keeps the old A for the device.
    write_build(&c.dir, "a.json", "image-C", "cccccccc", 0);
    assert!(c.control.rescan().unwrap());
    c.runtime.record_raw(b"x").unwrap();
    // A new session: it starts from empty directories.
    let rotated = c.dir.join("rotated");
    *c.control.session.lock().unwrap() = session(rotated.clone());
    c.runtime.record_raw(b"\r\n@@ID:aaaaaaaa\r\n").unwrap();
    let lines = c.identity_line("aaaaaaaa");
    assert!(contains(&lines, "switched to it"), "{lines:?}");
    assert!(c.decoded().iter().any(|l| l.ends_with("image-A")));
    std::fs::remove_dir_all(c.dir).ok();
}

#[tokio::test]
async fn repeated_rebuilds_of_a_pinned_file_do_not_exhaust_the_staging_budget() {
    let mut c = folder(&[("app.json", "image-0", "00000000", 100)], true);
    c.control.set_selection(false);
    for n in 1..=10u32 {
        let mut value: serde_json::Value = serde_json::from_str(&identified(
            &format!("image-{n}"),
            Some(&format!("{n:08x}")),
        ))
        .unwrap();
        value["pad"] = "x".repeat(7 * 1024 * 1024).into();
        std::fs::write(c.dir.join("log_dictionary_app.json"), value.to_string()).unwrap();
        c.control.rescan().unwrap();
        let (control, generation) = (c.control.clone(), c.control.status().generation);
        let task = tokio::spawn(async move { control.reload(generation).await });
        let outcome = apply(&mut c.runtime, &mut c.parser, &mut c.config, task).await;
        assert!(outcome.is_ok(), "rebuild {n}: {:?}", outcome.err());
    }
    std::fs::remove_dir_all(c.dir).ok();
}

#[tokio::test]
async fn back_to_auto_restores_the_binary_parser_after_a_hex_pin() {
    let mut c = catalog(&[
        ("a.json", "image-A", Some("aaaaaaaa")),
        ("b.json", "image-B", Some("bbbbbbbb")),
    ]);
    c.identity_line("bbbbbbbb"); // generation 1, B active, Auto
    let id_b = c.control.status().dictionary.unwrap().dictionary_id;
    let (control, id) = (c.control.clone(), id_b);
    let task = tokio::spawn(async move { control.activate(&id, "zephyr-dict-hex", 1).await });
    apply(&mut c.runtime, &mut c.parser, &mut c.config, task)
        .await
        .unwrap();
    assert_eq!(c.control.status().parser_type, "zephyr-dict-hex");

    let (control, generation) = (c.control.clone(), c.control.status().generation);
    let task = tokio::spawn(async move { control.auto(generation).await });
    let status = apply_or_skip(&mut c, task).await.unwrap();
    assert_eq!(
        (status.selection, status.parser_type.as_str()),
        (Some("auto"), "zephyr-dict")
    );
    assert!(c.decoded().iter().any(|l| l.ends_with("image-B")));
    std::fs::remove_dir_all(c.dir).ok();
}

#[test]
fn a_folder_of_broken_files_still_follows_the_device_once_a_file_is_fixed() {
    let (dir, manager) = setup();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("log_dictionary_a.json"), "not json").unwrap();
    let config = ParserConfig {
        parser_type: "zephyr-dict".into(),
        database: Some(DictionaryPaths::Multiple(
            crate::config::paths::discover_dictionaries(&dir).unwrap(),
        )),
        database_folder: Some(dir.display().to_string()),
        identity: Some(IdentityConfig {
            line_regex: REGEX.into(),
            db_field: "fw_id".into(),
        }),
        ..Default::default()
    };
    let (control, runtime) = DictionaryControl::new("UART_A", &config, manager).unwrap();
    assert!(control.status().dictionary.is_none());
    let config = runtime.current_config(config).unwrap();
    let parser = create_parser(&config);
    let mut c = Catalog {
        dir,
        control,
        runtime,
        parser,
        config,
    };
    // The file is repaired; the next identity line finds it without a restart.
    write_build(&c.dir, "a.json", "image-A", "aaaaaaaa", 100);
    let lines = c.identity_line("aaaaaaaa");
    assert!(contains(&lines, "switched to it"), "{lines:?}");
    assert!(c.decoded().iter().any(|l| l.ends_with("image-A")));
    std::fs::remove_dir_all(c.dir).ok();
}

// ---- review follow-ups ----

/// `record()` with `data` appended as the record's extra (hexdump) section.
fn record_with_data(data: &[u8]) -> Vec<u8> {
    let mut bytes = record();
    bytes[4..6].copy_from_slice(&(data.len() as u16).to_le_bytes());
    bytes.extend(data);
    bytes
}

#[test]
fn a_record_ending_in_what_looks_like_a_line_start_is_not_lost_when_the_uart_goes_quiet() {
    for with_identity in [false, true] {
        let mut c = folder(&[("a.json", "image-A", "aaaaaaaa", 10)], with_identity);
        let mut lines = c.feed(&record_with_data(b"\x01\x02\nABC"));
        for secs in [1, 2, 3, 5, 7] {
            lines.extend(c.runtime.on_idle(&mut c.parser, Duration::from_secs(secs)));
        }
        assert!(
            lines.iter().any(|l| l.ends_with("image-A")),
            "identity {with_identity}: {lines:?}"
        );
        std::fs::remove_dir_all(c.dir).ok();
    }
}

#[tokio::test]
async fn an_armed_marker_split_by_more_than_a_second_still_fires() {
    let mut c = catalog(&[("a.json", "image-A", Some("aaaaaaaa"))]);
    let control = c.control.clone();
    let json = identified("image-C", None);
    let task = tokio::spawn(async move { control.stage_with_regex(&json, Some("^SWITCH$")).await });
    apply(&mut c.runtime, &mut c.parser, &mut c.config, task)
        .await
        .unwrap();
    c.feed(b"\r\nSWI");
    c.runtime.on_idle(&mut c.parser, Duration::from_secs(2));
    let lines = c.feed(b"TCH\r\n");
    assert!(
        contains(&lines, "auto-activated by raw UART anchor"),
        "{lines:?}"
    );
    std::fs::remove_dir_all(c.dir).ok();
}

#[tokio::test]
async fn confirming_the_active_dictionary_does_not_cut_an_identity_marker_in_flight() {
    let mut c = catalog(&[
        ("a.json", "image-A", Some("aaaaaaaa")),
        ("b.json", "image-B", Some("bbbbbbbb")),
    ]);
    c.identity_line("bbbbbbbb"); // generation 1, B active, Auto
    let status = c.control.status();
    let (id_b, generation) = (status.dictionary.unwrap().dictionary_id, status.generation);
    c.feed(b"\r\n@@ID:"); // the marker starts...

    // ...the user pins the active B with the current generation, then goes back to Auto...
    let (control, id) = (c.control.clone(), id_b);
    let task = tokio::spawn(async move { control.activate(&id, "zephyr-dict", generation).await });
    apply(&mut c.runtime, &mut c.parser, &mut c.config, task)
        .await
        .unwrap();
    let control = c.control.clone();
    let task = tokio::spawn(async move { control.auto(generation).await });
    apply_or_skip(&mut c, task).await.unwrap();

    // ...and the marker ends: it is still seen whole.
    let lines = c.feed(b"aaaaaaaa\r\n");
    assert!(contains(&lines, "switched to it"), "{lines:?}");
    assert!(c.decoded().iter().any(|l| l.ends_with("image-A")));
    std::fs::remove_dir_all(c.dir).ok();
}

#[tokio::test]
async fn back_to_auto_restores_the_binary_parser_whatever_the_device_sent() {
    let mut c = catalog(&[
        ("a.json", "image-A", Some("aaaaaaaa")),
        ("b.json", "image-B", Some("bbbbbbbb")),
    ]);
    let id_a = c.control.status().dictionary.unwrap().dictionary_id;
    let (control, id) = (c.control.clone(), id_a);
    let task = tokio::spawn(async move { control.activate(&id, "zephyr-dict-hex", 0).await });
    apply(&mut c.runtime, &mut c.parser, &mut c.config, task)
        .await
        .unwrap(); // pinned A, decoded as HEX
    c.identity_line("cccccccc"); // unknown to the catalog

    let generation = c.control.status().generation;
    let control = c.control.clone();
    let task = tokio::spawn(async move { control.auto(generation).await });
    let status = apply_or_skip(&mut c, task).await.unwrap();
    assert_eq!(
        (status.selection, status.parser_type.as_str()),
        (Some("auto"), "zephyr-dict")
    );
    c.identity_line("aaaaaaaa");
    assert!(c.decoded().iter().any(|l| l.ends_with("image-A")));

    // Even when the identity matches the active dictionary, a HEX parser is not "already active".
    let id_a = c.control.status().dictionary.unwrap().dictionary_id;
    let generation = c.control.status().generation;
    let (control, id) = (c.control.clone(), id_a);
    let task =
        tokio::spawn(async move { control.activate(&id, "zephyr-dict-hex", generation).await });
    apply(&mut c.runtime, &mut c.parser, &mut c.config, task)
        .await
        .unwrap();
    c.control.set_selection(true);
    let lines = c.identity_line("aaaaaaaa");
    assert!(contains(&lines, "switched to it"), "{lines:?}");
    assert_eq!(c.control.status().parser_type, "zephyr-dict");
    std::fs::remove_dir_all(c.dir).ok();
}
