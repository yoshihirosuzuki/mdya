//! `run_with`, through the real submodules of `gateway`, with test doubles
//! of the other components.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use serde_json::json;
use tokio::runtime::RuntimeFlavor;

use crate::collection::CollectionInfo;
use crate::config::{Config, ConfigError, SettingChange, Settings, check_setting};
use crate::embedding::test_double::TestEmbedding;
use crate::embedding::{Embedding, EmbeddingSettings};
use crate::format::Format;
use crate::format::test_double::TestFormat;
use crate::index::Index;
use crate::index::test_double::TestIndex;
use crate::ingest::Ingest;
use crate::types::test_double::test_dir_lookup;
use crate::types::{BoxError, CollectionName, CollectionType, DirLookup, TypeAttributes};

use super::super::cli::LogFormat;
use super::super::log_progress::{LogFilter, log_filter};
use super::super::operations::version;
use super::super::test_double::captured::CapturedOutput;
use super::super::test_double::collections::TestCollections;
use super::super::test_double::config::{ConfigCall, TestConfig};
use super::super::test_double::ingest::TestIngest;
use super::super::test_double::query::TestQuery;
use super::super::test_double::watchdog::{TestWatchdog, WatchdogState};
use super::super::{Factories, Io, LogSettings, run_with};
use super::{Environment, hf_token, progress_terminal, size_limit};

/// The home directory that the tests give, an absolute path on the operating
/// system that runs them, written with that system's separator: mdya rebuilds
/// the paths it is given with that separator, and some tests compare them as
/// text. It lies under a file of the crate, so that nothing can be there:
/// looking for what mdya 0.4.x or earlier left in the settings and index
/// directory looks at the real file system.
#[cfg(windows)]
const HOME: &str = concat!(env!("CARGO_MANIFEST_DIR"), r"\Cargo.toml\home");
#[cfg(not(windows))]
const HOME: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml/home");

/// The working directory that the tests give, an absolute path on the
/// operating system that runs them, written with that system's separator and
/// under a file for the same reasons as [`HOME`].
#[cfg(windows)]
const WORK: &str = concat!(env!("CARGO_MANIFEST_DIR"), r"\Cargo.toml\work");
#[cfg(not(windows))]
const WORK: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml/work");

/// What a run is given, besides the arguments.
struct Setup {
    config: TestConfig,
    collections: TestCollections,
    query: TestQuery,
    dirs: DirLookup,
    env: Vec<(&'static str, &'static str)>,
    stdin: Vec<u8>,
    stderr_is_terminal: bool,
    /// Whether creating `format`, the first thing done, panics.
    format_panics: bool,
}

impl Setup {
    fn new() -> Self {
        Self {
            config: TestConfig::new(),
            collections: TestCollections::new(),
            query: TestQuery::new(),
            dirs: test_dir_lookup(Some(HOME), Ok(WORK)),
            env: Vec::new(),
            stdin: Vec::new(),
            stderr_is_terminal: false,
            format_panics: false,
        }
    }
}

/// What the factories received.
#[derive(Default)]
struct Records {
    /// Each factory called, in the order they were called.
    calls: Vec<FactoryCall>,
    /// Whether to color, and the log format, of each log receiver set.
    log_settings: Vec<(bool, LogFormat)>,
    /// Which logs each log receiver set writes.
    log_filters: Vec<LogFilter>,
    environment: Vec<Vec<(OsString, OsString)>>,
    config_dirs: Vec<PathBuf>,
    embeddings: Vec<EmbeddingRecord>,
    /// The function for the model cache directory of each `embedding`.
    model_cache_dirs: Vec<ModelCacheDir>,
    /// What the factories of the other components were given and made, by
    /// the address that each component has.
    components: Vec<ComponentRecord>,
}

/// A factory that was called, and the runtime that it was called in.
#[derive(Debug, PartialEq)]
struct FactoryCall {
    factory: &'static str,
    runtime: Option<RuntimeFlavor>,
}

/// What an `embedding` was created with.
#[derive(Debug, PartialEq)]
struct EmbeddingRecord {
    model: String,
    hf_token: Option<String>,
    ollama_endpoint: String,
    /// What its function for the model cache directory gave.
    model_cache_dir: Result<PathBuf, String>,
}

type ModelCacheDir = Arc<dyn Fn() -> Result<PathBuf, BoxError> + Send + Sync>;

/// A component that a factory made, and the components and the directory it
/// was made with, each component by its address.
#[derive(Debug, PartialEq)]
enum ComponentRecord {
    Embedding(usize),
    Index {
        made: usize,
        data_dir: PathBuf,
        embedding: usize,
    },
    Collections {
        data_dir: PathBuf,
        index: usize,
    },
    Query {
        embedding: usize,
        index: usize,
    },
    Format(usize),
    Ingests {
        format: usize,
        index: usize,
    },
}

/// The address of what `arc` holds, which two `Arc`s of the same component
/// share.
fn address<T: ?Sized>(arc: &Arc<T>) -> usize {
    Arc::as_ptr(arc).cast::<()>().addr()
}

struct Outcome {
    code: ExitCode,
    stdout: String,
    stderr: String,
    records: Records,
    watchdog: WatchdogState,
    config_calls: Vec<ConfigCall>,
}

fn run(args: &[&str], setup: Setup) -> Outcome {
    let records = Arc::new(Mutex::new(Records::default()));
    let record_call = {
        let records = Arc::clone(&records);
        move |factory: &'static str| {
            let runtime = tokio::runtime::Handle::try_current()
                .ok()
                .map(|handle| handle.runtime_flavor());
            records
                .lock()
                .unwrap()
                .calls
                .push(FactoryCall { factory, runtime });
        }
    };
    let watchdog = TestWatchdog::new();
    let config = Arc::new(setup.config);
    let collections = Arc::new(setup.collections);
    let query = Arc::new(setup.query);
    let format_panics = setup.format_panics;
    let factories = Factories {
        set_log_receiver: {
            let records = Arc::clone(&records);
            let record_call = record_call.clone();
            Box::new(move |settings: LogSettings| {
                record_call("log receiver");
                let mut records = records.lock().unwrap();
                records.log_settings.push((settings.color, settings.format));
                records.log_filters.push(settings.filter);
            })
        },
        set_process_environment: {
            let records = Arc::clone(&records);
            let record_call = record_call.clone();
            Box::new(move |variables| {
                record_call("environment");
                records.lock().unwrap().environment.push(variables);
            })
        },
        config: {
            let records = Arc::clone(&records);
            let config = Arc::clone(&config);
            let record_call = record_call.clone();
            Box::new(move |data_dir| {
                record_call("config");
                records.lock().unwrap().config_dirs.push(data_dir);
                Arc::clone(&config) as Arc<dyn Config>
            })
        },
        start_watchdog: watchdog.start_fn(),
        embedding: {
            let records = Arc::clone(&records);
            let record_call = record_call.clone();
            Box::new(move |settings: EmbeddingSettings| {
                record_call("embedding");
                let embedding: Arc<dyn Embedding> =
                    Arc::new(TestEmbedding::new("cl-nagoya/ruri-v3-30m", 256));
                let mut records = records.lock().unwrap();
                records.embeddings.push(EmbeddingRecord {
                    model: settings.model.clone(),
                    hf_token: settings.hf_token.clone(),
                    ollama_endpoint: settings.ollama_endpoint.clone(),
                    model_cache_dir: (settings.model_cache_dir)()
                        .map_err(|error| error.to_string()),
                });
                records
                    .model_cache_dirs
                    .push(Arc::clone(&settings.model_cache_dir));
                records
                    .components
                    .push(ComponentRecord::Embedding(address(&embedding)));
                embedding
            })
        },
        index: {
            let records = Arc::clone(&records);
            let record_call = record_call.clone();
            Box::new(move |data_dir, embedding, _fts_tokenizer| {
                record_call("index");
                let index: Arc<dyn Index> = Arc::new(TestIndex::new());
                records
                    .lock()
                    .unwrap()
                    .components
                    .push(ComponentRecord::Index {
                        made: address(&index),
                        data_dir,
                        embedding: address(&embedding),
                    });
                index
            })
        },
        collections: {
            let records = Arc::clone(&records);
            let record_call = record_call.clone();
            Box::new(move |data_dir, index| {
                record_call("collections");
                records
                    .lock()
                    .unwrap()
                    .components
                    .push(ComponentRecord::Collections {
                        data_dir,
                        index: address(&index),
                    });
                Arc::clone(&collections) as _
            })
        },
        query: {
            let records = Arc::clone(&records);
            let record_call = record_call.clone();
            Box::new(move |embedding, index| {
                record_call("query");
                records
                    .lock()
                    .unwrap()
                    .components
                    .push(ComponentRecord::Query {
                        embedding: address(&embedding),
                        index: address(&index),
                    });
                Arc::clone(&query) as _
            })
        },
        format: {
            let records = Arc::clone(&records);
            let record_call = record_call.clone();
            Box::new(move || {
                record_call("format");
                assert!(!format_panics, "a bug in creating format");
                let format: Arc<dyn Format> = Arc::new(TestFormat::new());
                records
                    .lock()
                    .unwrap()
                    .components
                    .push(ComponentRecord::Format(address(&format)));
                format
            })
        },
        ingests: {
            let records = Arc::clone(&records);
            Box::new(move |format, index| {
                record_call("ingests");
                records
                    .lock()
                    .unwrap()
                    .components
                    .push(ComponentRecord::Ingests {
                        format: address(&format),
                        index: address(&index),
                    });
                BTreeMap::from([(
                    CollectionType("raw".to_owned()),
                    Arc::new(TestIngest::new()) as Arc<dyn Ingest>,
                )])
            })
        },
        dirs: setup.dirs,
    };
    let stdout = CapturedOutput::new();
    let stderr = CapturedOutput::new();
    let io = Io {
        stdin: Box::new(Cursor::new(setup.stdin)),
        stdout: Box::new(stdout.clone()),
        stderr: Box::new(stderr.clone()),
        stdin_is_terminal: false,
        stdout_is_terminal: false,
        stderr_is_terminal: setup.stderr_is_terminal,
    };
    let args = std::iter::once("mdya")
        .chain(args.iter().copied())
        .map(OsString::from)
        .collect();
    let env = setup
        .env
        .iter()
        .map(|(name, value)| (OsString::from(name), OsString::from(value)))
        .collect();

    let code = run_with(args, env, io, factories);

    let records = std::mem::take(&mut *records.lock().unwrap());
    Outcome {
        code,
        stdout: stdout.text(),
        stderr: stderr.text(),
        records,
        watchdog: watchdog.state(),
        config_calls: config.calls(),
    }
}

/// The names of the factories called, in order.
fn factories_called(outcome: &Outcome) -> Vec<&'static str> {
    outcome
        .records
        .calls
        .iter()
        .map(|call| call.factory)
        .collect()
}

/// A collection of the given name, of the type that the tests' factories
/// make an ingest implementation for.
fn raw_collection(name: &str) -> CollectionInfo {
    CollectionInfo {
        name: CollectionName(name.to_owned()),
        collection_type: CollectionType("raw".to_owned()),
        attributes: TypeAttributes::default(),
        description: None,
    }
}

/// The settings that the configuration test double gives, changed by `change`.
fn settings_with(change: impl FnOnce(&mut Settings)) -> Settings {
    let mut settings = TestConfig::default_settings();
    change(&mut settings);
    settings
}

/// A configuration test double whose memory limit is `mb`. It answers `set`
/// with a change of the setting named to the number set, and `reset` with a
/// change to 8192, each from `mb`.
fn memory_limit_set_to(mb: u64) -> TestConfig {
    TestConfig::new()
        .on_current(move || {
            Ok(settings_with(|settings| {
                settings.resources_memory_limit_mb = mb
            }))
        })
        .on_change(move |call| {
            let (name, after) = match call {
                ConfigCall::Set { name, value } => (name, value.parse::<u64>().unwrap()),
                ConfigCall::Reset { name } => (name, 8192),
                ConfigCall::Current => unreachable!("reading the settings is not a change"),
            };
            Ok(SettingChange {
                name: check_setting(name, None).unwrap(),
                before: json!(mb),
                after: json!(after),
            })
        })
}

/// A setup whose configuration test double is [`memory_limit_set_to`]`(mb)`,
/// with `home` as the home directory: changing a setting takes the lock on
/// write operations in the settings and index directory.
fn memory_limit_setup(mb: u64, home: &tempfile::TempDir) -> Setup {
    let mut setup = Setup::new();
    setup.config = memory_limit_set_to(mb);
    setup.dirs = test_dir_lookup(Some(home.path().to_str().unwrap()), Ok(WORK));
    setup
}

/// The memory limits, in MB, that the watchdogs of a run were started with.
fn watched_memory_limits(outcome: &Outcome) -> Vec<u64> {
    outcome
        .watchdog
        .started
        .iter()
        .map(|settings| settings.memory_limit_mb)
        .collect()
}

/// The lines that an MCP client writes to start the exchange, and then to
/// make the calls given as `(id, tool, arguments)`.
fn mcp_requests(calls: &[(u64, &str, serde_json::Value)]) -> Vec<u8> {
    let start = [
        json!({
            "jsonrpc": "2.0",
            "id": 0,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "0" }
            }
        }),
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    ];
    let calls = calls.iter().map(|(id, tool, arguments)| {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": tool, "arguments": arguments }
        })
    });
    start
        .into_iter()
        .chain(calls)
        .map(|request| format!("{request}\n"))
        .collect::<String>()
        .into_bytes()
}

/// The answer of the given id among the lines that the MCP server wrote.
fn mcp_answer(stdout: &str, id: u64) -> serde_json::Value {
    stdout
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .find(|answer| answer["id"] == json!(id))
        .unwrap()
}

fn nothing_assembled(outcome: &Outcome) -> bool {
    outcome.records.environment.is_empty()
        && outcome.records.log_settings.is_empty()
        && outcome.records.config_dirs.is_empty()
}

// Before anything is assembled

#[test]
fn the_version_is_written_without_assembling_anything() {
    let outcome = run(&["--version"], Setup::new());

    assert_eq!(outcome.code, ExitCode::SUCCESS);
    assert_eq!(outcome.stdout, format!("{}\n", version().version));
    assert!(nothing_assembled(&outcome));
}

#[test]
fn the_help_is_written_without_assembling_anything() {
    let outcome = run(&["--help"], Setup::new());

    assert_eq!(outcome.code, ExitCode::SUCCESS);
    assert!(
        outcome.stdout.starts_with("Search your own documents"),
        "{}",
        outcome.stdout
    );
    assert!(nothing_assembled(&outcome));
}

#[test]
fn an_argument_that_is_not_valid_is_a_usage_error_before_anything_is_assembled() {
    let outcome = run(&["nosuch"], Setup::new());

    assert_eq!(outcome.code, ExitCode::from(2));
    assert_eq!(outcome.stdout, "");
    assert!(
        outcome
            .stderr
            .starts_with("Error: the arguments are not valid"),
        "{}",
        outcome.stderr
    );
    assert!(nothing_assembled(&outcome));
}

#[test]
fn a_confirmation_without_a_terminal_is_a_usage_error_before_anything_is_assembled() {
    let outcome = run(&["collection", "remove", "notes"], Setup::new());

    assert_eq!(outcome.code, ExitCode::from(2));
    assert!(
        outcome.stderr.contains("a confirmation is needed"),
        "{}",
        outcome.stderr
    );
    assert!(nothing_assembled(&outcome));
}

#[test]
fn a_log_level_that_is_not_valid_is_a_usage_error_before_anything_is_assembled() {
    let outcome = run(&["--log-level", "loud", "status"], Setup::new());

    assert_eq!(outcome.code, ExitCode::from(2));
    assert!(
        outcome
            .stderr
            .contains("the log level \"loud\" is not valid"),
        "{}",
        outcome.stderr
    );
    assert!(nothing_assembled(&outcome));
}

// The settings and index directory

#[test]
fn the_default_settings_and_index_directory_is_under_the_home_directory() {
    let outcome = run(&["config", "list"], Setup::new());

    let data_dir = Path::new(HOME).join(".mdya");
    assert_eq!(outcome.code, ExitCode::SUCCESS, "{}", outcome.stderr);
    assert_eq!(outcome.records.config_dirs, [data_dir.as_path()]);
    assert_eq!(
        outcome.records.environment,
        [crate::index::process_environment(&data_dir)]
    );
}

#[test]
fn a_relative_settings_and_index_directory_is_resolved_from_the_working_directory() {
    let outcome = run(&["--data-dir", "data", "config", "list"], Setup::new());

    assert_eq!(outcome.records.config_dirs, [Path::new(WORK).join("data")]);
}

#[test]
fn a_settings_and_index_directory_that_cannot_be_determined_ends_before_anything_is_assembled() {
    let mut setup = Setup::new();
    setup.dirs = test_dir_lookup(None, Ok(WORK));

    let outcome = run(&["config", "list"], setup);

    assert_eq!(outcome.code, ExitCode::from(1));
    assert!(
        outcome
            .stderr
            .starts_with("Error: the settings and index directory cannot be determined"),
        "{}",
        outcome.stderr
    );
    assert!(nothing_assembled(&outcome));
}

#[test]
fn a_relative_data_dir_without_a_working_directory_ends_before_anything_is_assembled() {
    let mut setup = Setup::new();
    setup.dirs = test_dir_lookup(Some(HOME), Err(std::io::ErrorKind::NotFound));

    let outcome = run(&["--data-dir", "data", "config", "list"], setup);

    assert_eq!(outcome.code, ExitCode::from(1));
    assert!(
        outcome
            .stderr
            .starts_with("Error: the settings and index directory cannot be determined"),
        "{}",
        outcome.stderr
    );
    assert!(nothing_assembled(&outcome));
}

#[test]
fn the_version_and_the_help_need_no_settings_and_index_directory() {
    for args in [&["--version"][..], &["-v"], &["--help"], &[]] {
        let mut setup = Setup::new();
        setup.dirs = test_dir_lookup(None, Err(std::io::ErrorKind::NotFound));

        let outcome = run(args, setup);

        assert_eq!(outcome.code, ExitCode::SUCCESS, "{}", outcome.stderr);
    }
}

// What mdya 0.4.x or earlier left in the settings and index directory

/// A settings and index directory of its own, holding each of `names` as a
/// file.
fn data_dir_with_files(names: &[&str]) -> tempfile::TempDir {
    let data_dir = tempfile::tempdir().unwrap();
    for name in names {
        std::fs::write(data_dir.path().join(name), b"left by mdya 0.4.x\n").unwrap();
    }
    data_dir
}

/// The first line of the error about what mdya 0.4.x or earlier left at
/// `places`, with its line break.
fn old_version_error_line(places: &[PathBuf]) -> String {
    let places: Vec<String> = places
        .iter()
        .map(|place| format!("\"{}\"", place.display()))
        .collect();
    format!(
        "Error: mdya 0.4.x or earlier left its settings or index here, and this mdya does not use them: {}\n",
        places.join(", ")
    )
}

/// The warning about what mdya 0.4.x or earlier left at `places`, next to
/// what this mdya keeps.
fn old_version_warning(places: &[PathBuf]) -> String {
    let places: Vec<String> = places
        .iter()
        .map(|place| format!("\"{}\"", place.display()))
        .collect();
    format!(
        "mdya 0.4.x or earlier left its settings or index here, and this mdya does not use them: {}. Delete what is shown or move it elsewhere.",
        places.join(", ")
    )
}

/// Places what this mdya keeps in `data_dir`, as `config` and `collection`
/// leave it: the settings file, or the directory LanceDB is opened in.
fn place_what_this_mdya_keeps(data_dir: &Path, name: &str) {
    let place = data_dir.join(name);
    match name {
        "lancedb" => std::fs::create_dir(place).unwrap(),
        _ => std::fs::write(place, b"{}").unwrap(),
    }
}

/// The warnings among `logs` that are about what mdya 0.4.x or earlier left.
fn old_version_warnings(logs: &[crate::test_support::log_receiver::LogRecord]) -> Vec<String> {
    logs.iter()
        .filter(|log| log.message.contains("mdya 0.4.x or earlier"))
        .inspect(|log| assert_eq!(log.level, tracing::Level::WARN, "{log:?}"))
        .map(|log| log.message.clone())
        .collect()
}

#[test]
fn each_name_that_mdya_0_4_left_ends_with_its_place_before_anything_is_assembled() {
    for name in ["config.yml", "index"] {
        let data_dir = data_dir_with_files(&[name]);
        let data_dir_arg = data_dir.path().to_str().unwrap();

        let outcome = run(
            &["--data-dir", data_dir_arg, "config", "list"],
            Setup::new(),
        );

        assert_eq!(outcome.code, ExitCode::from(1), "{name}");
        assert_eq!(outcome.stdout, "", "{name}");
        assert!(
            outcome
                .stderr
                .starts_with(&old_version_error_line(&[data_dir.path().join(name)])),
            "{}",
            outcome.stderr
        );
        assert!(nothing_assembled(&outcome), "{name}");
    }
}

#[test]
fn the_places_that_mdya_0_4_left_are_listed_in_order_and_left_as_they_are() {
    let data_dir = tempfile::tempdir().unwrap();
    let config = data_dir.path().join("config.yml");
    let index = data_dir.path().join("index");
    let models = data_dir.path().join("lance-models");
    std::fs::create_dir(&models).unwrap();
    std::fs::create_dir(&index).unwrap();
    std::fs::write(&config, b"embedding: old\n").unwrap();

    let outcome = run(
        &["--data-dir", data_dir.path().to_str().unwrap(), "status"],
        Setup::new(),
    );

    assert_eq!(outcome.code, ExitCode::from(1));
    assert!(
        outcome
            .stderr
            .starts_with(&old_version_error_line(&[config.clone(), index.clone()])),
        "{}",
        outcome.stderr
    );
    assert_eq!(std::fs::read(&config).unwrap(), b"embedding: old\n");
    assert!(index.is_dir() && models.is_dir());
}

#[test]
fn lance_models_alone_is_not_taken_for_what_mdya_0_4_left() {
    let empty = tempfile::tempdir().unwrap();
    std::fs::create_dir(empty.path().join("lance-models")).unwrap();
    let filled = tempfile::tempdir().unwrap();
    let dictionary = filled.path().join("lance-models/lindera/ipadic");
    std::fs::create_dir_all(&dictionary).unwrap();
    std::fs::write(dictionary.join("config.yml"), b"segmenter: {}\n").unwrap();
    for data_dir in [empty, filled] {
        let data_dir_arg = data_dir.path().to_str().unwrap();

        let (outcome, logs) = crate::test_support::log_receiver::capture(|| {
            run(
                &["--data-dir", data_dir_arg, "config", "list"],
                Setup::new(),
            )
        });

        assert_eq!(outcome.code, ExitCode::SUCCESS, "{}", outcome.stderr);
        assert_eq!(old_version_warnings(&logs), Vec::<String>::new());
    }
}

#[test]
fn what_mdya_0_4_left_next_to_what_this_mdya_keeps_is_warned_about_and_the_operation_goes_on() {
    let old_names: [&[&str]; 3] = [&["config.yml"], &["index"], &["config.yml", "index"]];
    for old in old_names {
        for kept in ["config.json", "lancedb"] {
            let data_dir = data_dir_with_files(old);
            place_what_this_mdya_keeps(data_dir.path(), kept);
            let data_dir_arg = data_dir.path().to_str().unwrap();

            let (outcome, logs) = crate::test_support::log_receiver::capture(|| {
                run(
                    &["--data-dir", data_dir_arg, "collection", "list"],
                    Setup::new(),
                )
            });

            assert_eq!(
                outcome.code,
                ExitCode::SUCCESS,
                "{old:?} {kept}: {}",
                outcome.stderr
            );
            let places: Vec<PathBuf> = old.iter().map(|name| data_dir.path().join(name)).collect();
            assert_eq!(
                old_version_warnings(&logs),
                [old_version_warning(&places)],
                "{old:?} {kept}"
            );
            assert!(!nothing_assembled(&outcome), "{old:?} {kept}");
        }
    }
}

#[test]
fn the_machine_readable_result_is_the_same_with_the_warning() {
    let warned = data_dir_with_files(&["config.yml"]);
    place_what_this_mdya_keeps(warned.path(), "config.json");
    let plain = tempfile::tempdir().unwrap();
    place_what_this_mdya_keeps(plain.path(), "config.json");

    let outcomes = [warned, plain].map(|data_dir| {
        run(
            &[
                "--data-dir",
                data_dir.path().to_str().unwrap(),
                "collection",
                "list",
                "--json",
            ],
            Setup::new(),
        )
    });

    assert_eq!(outcomes[0].code, outcomes[1].code);
    assert_eq!(outcomes[0].stdout, outcomes[1].stdout);
}

#[test]
fn only_the_settings_file_and_the_lancedb_count_as_what_this_mdya_keeps() {
    for other in ["gateway_write.lock", "index_language_models"] {
        let data_dir = data_dir_with_files(&["config.yml"]);
        std::fs::create_dir(data_dir.path().join(other)).unwrap();

        let outcome = run(
            &["--data-dir", data_dir.path().to_str().unwrap(), "status"],
            Setup::new(),
        );

        assert_eq!(outcome.code, ExitCode::from(1), "{other}");
        assert!(
            outcome
                .stderr
                .starts_with(&old_version_error_line(&[data_dir
                    .path()
                    .join("config.yml")])),
            "{}",
            outcome.stderr
        );
        assert!(nothing_assembled(&outcome), "{other}");
    }
}

#[cfg(unix)]
#[test]
fn a_symbolic_link_that_mdya_0_4_left_counts_without_being_followed() {
    let data_dir = tempfile::tempdir().unwrap();
    let index = data_dir.path().join("index");
    std::os::unix::fs::symlink(data_dir.path().join("nowhere"), &index).unwrap();

    let outcome = run(
        &["--data-dir", data_dir.path().to_str().unwrap(), "status"],
        Setup::new(),
    );

    assert_eq!(outcome.code, ExitCode::from(1));
    assert!(
        outcome
            .stderr
            .starts_with(&old_version_error_line(&[index])),
        "{}",
        outcome.stderr
    );
}

#[test]
fn what_this_mdya_places_is_not_taken_for_what_mdya_0_4_left() {
    let data_dir = tempfile::tempdir().unwrap();
    let dictionary = data_dir.path().join("index_language_models/lindera/ipadic");
    std::fs::create_dir_all(&dictionary).unwrap();
    std::fs::write(dictionary.join("config.yml"), b"").unwrap();
    std::fs::create_dir(data_dir.path().join("lancedb")).unwrap();
    std::fs::write(data_dir.path().join("config.json"), b"{}").unwrap();
    std::fs::write(data_dir.path().join("gateway_write.lock"), b"").unwrap();

    let outcome = run(
        &[
            "--data-dir",
            data_dir.path().to_str().unwrap(),
            "config",
            "list",
        ],
        Setup::new(),
    );

    assert_eq!(outcome.code, ExitCode::SUCCESS, "{}", outcome.stderr);
    assert_eq!(outcome.records.config_dirs, [data_dir.path()]);
}

#[test]
fn the_version_and_the_help_do_not_look_at_what_mdya_0_4_left() {
    let data_dir = data_dir_with_files(&["config.yml"]);
    let data_dir_arg = data_dir.path().to_str().unwrap();
    for flag in ["--version", "--help"] {
        let outcome = run(&["--data-dir", data_dir_arg, flag], Setup::new());

        assert_eq!(outcome.code, ExitCode::SUCCESS, "{}", outcome.stderr);
        assert!(nothing_assembled(&outcome), "{flag}");
    }
}

#[test]
fn a_usage_error_is_shown_before_what_mdya_0_4_left() {
    let data_dir = data_dir_with_files(&["config.yml"]);
    let data_dir_arg = data_dir.path().to_str().unwrap();

    let log_level = run(
        &["--data-dir", data_dir_arg, "--log-level", "loud", "status"],
        Setup::new(),
    );
    let argument = run(&["--data-dir", data_dir_arg, "nosuch"], Setup::new());

    assert_eq!(log_level.code, ExitCode::from(2));
    assert!(
        log_level
            .stderr
            .contains("the log level \"loud\" is not valid"),
        "{}",
        log_level.stderr
    );
    assert_eq!(argument.code, ExitCode::from(2));
    assert!(
        argument
            .stderr
            .starts_with("Error: the arguments are not valid"),
        "{}",
        argument.stderr
    );
}

#[test]
fn the_mcp_server_does_not_start_over_what_mdya_0_4_left() {
    let data_dir = data_dir_with_files(&["index"]);
    let mut setup = Setup::new();
    setup.stdin = mcp_requests(&[]);

    let outcome = run(
        &["--data-dir", data_dir.path().to_str().unwrap(), "mcp"],
        setup,
    );

    assert_eq!(outcome.code, ExitCode::from(1));
    assert_eq!(outcome.stdout, "");
    assert!(
        outcome
            .stderr
            .starts_with(&old_version_error_line(&[data_dir.path().join("index")])),
        "{}",
        outcome.stderr
    );
    assert!(nothing_assembled(&outcome));
}

#[test]
fn the_mcp_server_starts_with_a_warning_over_what_mdya_0_4_left_next_to_what_this_mdya_keeps() {
    let data_dir = data_dir_with_files(&["index"]);
    place_what_this_mdya_keeps(data_dir.path(), "lancedb");
    let mut setup = Setup::new();
    setup.stdin = mcp_requests(&[]);

    let (outcome, logs) = crate::test_support::log_receiver::capture(|| {
        run(
            &["--data-dir", data_dir.path().to_str().unwrap(), "mcp"],
            setup,
        )
    });

    assert_eq!(outcome.code, ExitCode::SUCCESS, "{}", outcome.stderr);
    assert_eq!(
        mcp_answer(&outcome.stdout, 0)["result"]["serverInfo"]["name"],
        json!("mdya")
    );
    assert_eq!(
        old_version_warnings(&logs),
        [old_version_warning(&[data_dir.path().join("index")])]
    );
}

// Assembling

#[test]
fn the_environment_and_the_log_receiver_are_set_before_the_multi_thread_runtime_starts() {
    let outcome = run(&["config", "list"], Setup::new());

    let calls = &outcome.records.calls;
    assert_eq!(
        calls[..3],
        [
            FactoryCall {
                factory: "environment",
                runtime: None,
            },
            FactoryCall {
                factory: "log receiver",
                runtime: None,
            },
            FactoryCall {
                factory: "config",
                runtime: Some(RuntimeFlavor::MultiThread),
            },
        ]
    );
    assert!(
        calls[3..]
            .iter()
            .all(|call| call.runtime == Some(RuntimeFlavor::MultiThread)),
        "{calls:?}"
    );
}

#[test]
fn settings_that_cannot_be_read_end_before_the_index_is_created_so_nothing_is_maintained() {
    let mut setup = Setup::new();
    setup.config = TestConfig::new().on_current(|| {
        Err(ConfigError::CannotRead {
            source: "the file is broken".into(),
        })
    });

    let outcome = run(&["optimize"], setup);

    assert_eq!(outcome.code, ExitCode::from(1));
    assert_eq!(
        factories_called(&outcome),
        ["environment", "log receiver", "config"]
    );
}

#[test]
fn each_component_is_created_with_the_directory_and_the_components_it_uses() {
    let outcome = run(&["config", "list"], Setup::new());

    let data_dir = Path::new(HOME).join(".mdya");
    let components = &outcome.records.components;
    let [
        ComponentRecord::Format(format),
        ComponentRecord::Embedding(embedding),
        ComponentRecord::Index {
            made: index,
            data_dir: index_data_dir,
            embedding: index_embedding,
        },
        collections,
        query,
        ingests,
    ] = &components[..]
    else {
        panic!("{components:?}");
    };
    assert_eq!(index_data_dir, &data_dir);
    assert_eq!(index_embedding, embedding);
    assert_eq!(
        collections,
        &ComponentRecord::Collections {
            data_dir,
            index: *index,
        }
    );
    assert_eq!(
        query,
        &ComponentRecord::Query {
            embedding: *embedding,
            index: *index,
        }
    );
    assert_eq!(
        ingests,
        &ComponentRecord::Ingests {
            format: *format,
            index: *index,
        }
    );
}

#[test]
fn settings_that_cannot_be_read_end_before_the_watchdog_starts() {
    let mut setup = Setup::new();
    setup.config = TestConfig::new().on_current(|| {
        Err(ConfigError::CannotRead {
            source: "the file is broken".into(),
        })
    });

    let outcome = run(&["status"], setup);

    assert_eq!(outcome.code, ExitCode::from(1));
    assert!(
        outcome
            .stderr
            .starts_with("Error: the settings cannot be read"),
        "{}",
        outcome.stderr
    );
    assert!(outcome.watchdog.started.is_empty());
}

#[test]
fn the_watchdog_runs_with_the_memory_limit_until_the_operation_ends() {
    let outcome = run(&["collection", "list"], Setup::new());

    let started = &outcome.watchdog.started;
    assert_eq!(started.len(), 1);
    assert_eq!(started[0].memory_limit_mb, 8192);
    assert_eq!(started[0].exit_code, 137);
    assert!(
        started[0]
            .message
            .starts_with("Error: mdya's memory usage went over the limit of 8192 MB"),
        "{}",
        started[0].message
    );
    assert!(started[0].message.ends_with('\n'));
    assert_eq!(outcome.watchdog.running, 0);
}

// Showing the settings and setting or resetting the memory limit are watched
// at 8192 MB at the least (`LEAST_MEMORY_LIMIT_FOR_THE_MEMORY_LIMIT_MB` in
// `entry.rs`), so that however low the memory limit is set, the user can see
// it and raise it again.

#[test]
fn showing_the_settings_under_a_memory_limit_of_1_mb_shows_it_and_is_watched_at_8192_mb() {
    let home = tempfile::tempdir().unwrap();

    let human = run(&["config", "list"], memory_limit_setup(1, &home));
    let json = run(&["config", "list", "--json"], memory_limit_setup(1, &home));

    assert_eq!(human.code, ExitCode::SUCCESS, "{}", human.stderr);
    assert!(
        human.stdout.contains("resources.memory_limit_mb = 1\n"),
        "{}",
        human.stdout
    );
    assert_eq!(watched_memory_limits(&human), [8192]);
    assert!(
        human.watchdog.started[0]
            .message
            .starts_with("Error: mdya's memory usage went over the limit of 8192 MB"),
        "{}",
        human.watchdog.started[0].message
    );
    assert_eq!(json.code, ExitCode::SUCCESS, "{}", json.stderr);
    let shown: serde_json::Value = serde_json::from_str(&json.stdout).unwrap();
    assert_eq!(shown["resources.memory_limit_mb"], json!(1));
    assert_eq!(watched_memory_limits(&json), [8192]);
}

#[test]
fn changing_a_memory_limit_of_1_mb_changes_it_and_is_watched_at_8192_mb() {
    let changes: [(&[&str], ConfigCall, &str); 4] = [
        (
            &["config", "set", "resources.memory_limit_mb", "8192"],
            ConfigCall::Set {
                name: "resources.memory_limit_mb".to_owned(),
                value: "8192".to_owned(),
            },
            "Changed resources.memory_limit_mb from 1 to 8192.\n",
        ),
        (
            &["config", "set", "resources.memory_limit_mb", "2"],
            ConfigCall::Set {
                name: "resources.memory_limit_mb".to_owned(),
                value: "2".to_owned(),
            },
            "Changed resources.memory_limit_mb from 1 to 2.\n",
        ),
        (
            &["config", "set", "resources.memory_limit_mb", "1"],
            ConfigCall::Set {
                name: "resources.memory_limit_mb".to_owned(),
                value: "1".to_owned(),
            },
            "Changed resources.memory_limit_mb from 1 to 1.\n",
        ),
        (
            &["config", "reset", "resources.memory_limit_mb"],
            ConfigCall::Reset {
                name: "resources.memory_limit_mb".to_owned(),
            },
            "Changed resources.memory_limit_mb from 1 to 8192.\n",
        ),
    ];
    for (args, call, message) in changes {
        let home = tempfile::tempdir().unwrap();

        let outcome = run(args, memory_limit_setup(1, &home));

        assert_eq!(
            outcome.code,
            ExitCode::SUCCESS,
            "{args:?}: {}",
            outcome.stderr
        );
        assert_eq!(outcome.stderr, message, "{args:?}");
        assert_eq!(
            outcome.config_calls,
            [ConfigCall::Current, call],
            "{args:?}"
        );
        assert_eq!(watched_memory_limits(&outcome), [8192], "{args:?}");
    }
}

#[test]
fn other_operations_are_watched_at_a_memory_limit_of_1_mb() {
    let others: [&[&str]; 4] = [
        &["collection", "list"],
        &["config", "set", "resources.embedding_parallelism", "4"],
        &["config", "reset", "resources.embedding_parallelism"],
        &["mcp"],
    ];
    for args in others {
        let home = tempfile::tempdir().unwrap();

        let outcome = run(args, memory_limit_setup(1, &home));

        assert_eq!(watched_memory_limits(&outcome), [1], "{args:?}");
    }
}

#[test]
fn showing_the_settings_and_changing_the_memory_limit_are_watched_at_a_memory_limit_above_8192_mb()
{
    let operations: [&[&str]; 2] = [
        &["config", "list"],
        &["config", "set", "resources.memory_limit_mb", "1"],
    ];
    for args in operations {
        let home = tempfile::tempdir().unwrap();

        let outcome = run(args, memory_limit_setup(16384, &home));

        assert_eq!(
            outcome.code,
            ExitCode::SUCCESS,
            "{args:?}: {}",
            outcome.stderr
        );
        assert_eq!(watched_memory_limits(&outcome), [16384], "{args:?}");
    }
}

#[test]
fn a_memory_limit_of_0_turns_the_watchdog_off_for_every_operation() {
    let operations: [&[&str]; 3] = [
        &["config", "list"],
        &["config", "set", "resources.memory_limit_mb", "8192"],
        &["collection", "list"],
    ];
    for args in operations {
        let home = tempfile::tempdir().unwrap();

        let outcome = run(args, memory_limit_setup(0, &home));

        assert_eq!(
            outcome.code,
            ExitCode::SUCCESS,
            "{args:?}: {}",
            outcome.stderr
        );
        assert_eq!(watched_memory_limits(&outcome), [0], "{args:?}");
    }
}

#[test]
fn embedding_gets_the_model_the_token_and_the_default_model_cache_directory() {
    let mut setup = Setup::new();
    setup.env = vec![("HF_TOKEN", "hf_secret")];

    let outcome = run(&["config", "list"], setup);

    assert_eq!(
        outcome.records.embeddings,
        [EmbeddingRecord {
            model: "cl-nagoya/ruri-v3-30m".to_owned(),
            hf_token: Some("hf_secret".to_owned()),
            ollama_endpoint: "http://127.0.0.1:11434".to_owned(),
            model_cache_dir: Ok(Path::new(HOME).join(".mdya-models")),
        }]
    );
}

#[test]
fn a_relative_model_cache_directory_is_resolved_from_the_working_directory() {
    let outcome = run(
        &["--model-cache-dir", "models", "config", "list"],
        Setup::new(),
    );

    assert_eq!(
        outcome.records.embeddings[0].model_cache_dir,
        Ok(Path::new(WORK).join("models"))
    );
}

#[test]
fn a_model_cache_directory_that_cannot_be_determined_is_an_error_only_when_it_is_asked_for() {
    let mut setup = Setup::new();
    setup.dirs = test_dir_lookup(Some(HOME), Err(std::io::ErrorKind::NotFound));

    let outcome = run(&["--model-cache-dir", "models", "config", "list"], setup);

    assert_eq!(outcome.code, ExitCode::SUCCESS, "{}", outcome.stderr);
    assert_eq!(
        outcome.records.embeddings[0].model_cache_dir,
        Err("the embedding model cache directory cannot be determined".to_owned())
    );
}

#[test]
fn an_empty_hf_token_is_no_token() {
    let mut setup = Setup::new();
    setup.env = vec![("HF_TOKEN", "")];

    let outcome = run(&["config", "list"], setup);

    assert_eq!(outcome.records.embeddings[0].hf_token, None);
}

#[test]
fn the_operation_runs_on_the_assembled_components() {
    let outcome = run(&["config", "list", "--json"], Setup::new());

    assert_eq!(outcome.code, ExitCode::SUCCESS, "{}", outcome.stderr);
    let settings: serde_json::Value = serde_json::from_str(&outcome.stdout).unwrap();
    assert_eq!(settings["embedding.model"], json!("cl-nagoya/ruri-v3-30m"));
}

#[test]
fn embedding_gets_the_ollama_endpoint_of_the_settings() {
    let mut setup = Setup::new();
    setup.config = TestConfig::new().on_current(|| {
        Ok(settings_with(|settings| {
            settings.embedding_ollama_endpoint = "http://192.0.2.1:11434".to_owned();
        }))
    });

    let outcome = run(&["config", "list"], setup);

    assert_eq!(
        outcome.records.embeddings[0].ollama_endpoint,
        "http://192.0.2.1:11434"
    );
}

#[test]
fn a_relative_model_cache_directory_is_resolved_from_the_working_directory_when_it_is_asked_for() {
    let working_dir = Arc::new(Mutex::new(PathBuf::from(WORK)));
    let mut setup = Setup::new();
    setup.dirs = DirLookup {
        home_dir: Arc::new(|| Some(PathBuf::from(HOME))),
        current_dir: {
            let working_dir = Arc::clone(&working_dir);
            Arc::new(move || Ok(working_dir.lock().unwrap().clone()))
        },
    };
    let outcome = run(&["--model-cache-dir", "models", "config", "list"], setup);
    // The working directory changes later, as it can while the MCP server
    // runs.
    let moved = Path::new(WORK).join("moved");
    *working_dir.lock().unwrap() = moved.clone();

    let model_cache_dir = &outcome.records.model_cache_dirs[0];

    assert_eq!(model_cache_dir().unwrap(), moved.join("models"));
}

#[test]
fn the_cli_output_size_limit_of_the_settings_applies_to_the_document_got() {
    let mut setup = Setup::new();
    setup.config = TestConfig::new()
        .on_current(|| Ok(settings_with(|settings| settings.get_cli_limit_bytes = 4)));
    setup.collections = TestCollections::with(vec![raw_collection("notes")]);
    setup.query = TestQuery::new().on_get_document(|_, _, _| Ok("12345".to_owned()));

    let outcome = run(&["get", "notes", "a.md"], setup);

    assert_eq!(outcome.code, ExitCode::from(1));
    assert!(
        outcome.stderr.contains("over the limit of 4 bytes"),
        "{}",
        outcome.stderr
    );
}

// The logs and the colors

#[test]
fn the_log_receiver_gets_the_log_level() {
    let outcome = run(
        &["--log-level", "mdya=debug", "config", "list"],
        Setup::new(),
    );

    let (filter, _) = log_filter(Some("mdya=debug"), None).unwrap();
    assert_eq!(outcome.records.log_filters, [filter]);
}

#[test]
fn a_message_is_written_to_stderr_whatever_the_log_level() {
    // A directory of its own: the operation takes the lock on write
    // operations in the settings and index directory.
    let home = tempfile::tempdir().unwrap();
    let mut setup = Setup::new();
    setup.dirs = test_dir_lookup(Some(home.path().to_str().unwrap()), Ok(WORK));

    // The log receiver of the tests writes nothing, so the message reaches
    // stderr without the logs.
    let outcome = run(&["--log-level", "error", "optimize"], setup);

    assert_eq!(outcome.code, ExitCode::SUCCESS, "{}", outcome.stderr);
    assert!(
        outcome.stderr.contains("Maintained the index."),
        "{}",
        outcome.stderr
    );
}

#[test]
fn the_log_receiver_gets_the_log_format() {
    let outcome = run(&["--log-format", "json", "config", "list"], Setup::new());

    assert_eq!(outcome.records.log_settings, [(false, LogFormat::Json)]);
}

#[test]
fn stderr_is_colored_only_on_a_terminal_without_no_color() {
    let colored = |args: &[&str], terminal: bool, env: Vec<(&'static str, &'static str)>| {
        let mut setup = Setup::new();
        setup.stderr_is_terminal = terminal;
        setup.env = env;
        run(args, setup).records.log_settings[0].0
    };

    assert!(colored(&["config", "list"], true, vec![]));
    assert!(!colored(&["config", "list"], false, vec![]));
    assert!(!colored(&["--no-color", "config", "list"], true, vec![]));
    assert!(!colored(&["config", "list"], true, vec![("NO_COLOR", "")]));
}

#[test]
fn an_error_in_reading_the_arguments_is_not_colored_with_no_color() {
    let mut setup = Setup::new();
    setup.stderr_is_terminal = true;

    let outcome = run(&["--no-color", "nosuch"], setup);

    assert!(
        outcome.stderr.starts_with("Error: "),
        "{:?}",
        outcome.stderr
    );
}

#[test]
fn the_version_and_the_help_create_no_component() {
    for args in [&["--version"][..], &["-v"], &["--help"], &[]] {
        let mut setup = Setup::new();
        // `format` would panic if it were created.
        setup.format_panics = true;

        let outcome = run(args, setup);

        assert_eq!(outcome.code, ExitCode::SUCCESS, "{}", outcome.stderr);
    }
}

#[test]
fn format_that_reading_the_arguments_did_not_use_is_created_by_the_assembly() {
    let mut setup = Setup::new();
    setup.format_panics = true;

    // Reading these arguments does not use `format`; the assembly creates it.
    let outcome = run(&["config", "list"], setup);

    assert_eq!(outcome.code, ExitCode::from(101));
    assert!(
        outcome
            .stderr
            .starts_with("It happened while preparing to run mdya config list.\n"),
        "{}",
        outcome.stderr
    );
}

// Unexpected failures

#[test]
fn a_panic_while_reading_the_arguments_is_reported_as_an_unexpected_failure() {
    let mut setup = Setup::new();
    setup.format_panics = true;

    // Checking the file type creates `format`, which panics.
    let outcome = run(
        &["put", "notes", "a.md", "--file-type", "md", "a.md"],
        setup,
    );

    assert_eq!(outcome.code, ExitCode::from(101));
    assert!(
        outcome.stderr.starts_with(
            "It happened while reading the arguments.\n\
             Error: an unexpected failure occurred, which is a bug in mdya"
        ),
        "{}",
        outcome.stderr
    );
}

#[test]
fn a_panic_while_assembling_says_which_command_was_being_prepared() {
    let mut setup = Setup::new();
    setup.config = TestConfig::new().on_current(|| panic!("a bug in reading the settings"));

    let outcome = run(&["status"], setup);

    assert_eq!(outcome.code, ExitCode::from(101));
    assert!(
        outcome
            .stderr
            .starts_with("It happened while preparing to run mdya status.\n"),
        "{}",
        outcome.stderr
    );
}

#[test]
fn a_panic_while_running_says_which_command_was_running() {
    let mut setup = Setup::new();
    setup.collections = TestCollections::new().on_list(|| panic!("a bug in listing"));

    let outcome = run(&["collection", "list"], setup);

    assert_eq!(outcome.code, ExitCode::from(101));
    assert!(
        outcome
            .stderr
            .starts_with("It happened while running mdya collection list.\n"),
        "{}",
        outcome.stderr
    );
}

// The MCP server over stdio

#[test]
fn the_mcp_server_answers_over_the_given_stdin_and_stdout_and_ends_when_stdin_ends() {
    let requests = [
        json!({
            "jsonrpc": "2.0",
            "id": 0,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "0" }
            }
        }),
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    ];
    let mut setup = Setup::new();
    setup.stdin = requests
        .iter()
        .map(|request| format!("{request}\n"))
        .collect::<String>()
        .into_bytes();

    let outcome = run(&["mcp"], setup);

    assert_eq!(outcome.code, ExitCode::SUCCESS, "{}", outcome.stderr);
    let answer: serde_json::Value =
        serde_json::from_str(outcome.stdout.lines().next().unwrap()).unwrap();
    assert_eq!(answer["id"], json!(0));
    assert_eq!(answer["result"]["serverInfo"]["name"], json!("mdya"));
}

#[test]
fn the_mcp_server_assembles_the_components_and_reads_the_settings_once_for_all_its_calls() {
    let mut setup = Setup::new();
    setup.stdin = mcp_requests(&[
        (1, "list_collections", json!({})),
        (2, "list_collections", json!({})),
    ]);

    let outcome = run(&["mcp"], setup);

    assert_eq!(outcome.code, ExitCode::SUCCESS, "{}", outcome.stderr);
    for id in [1, 2] {
        let answer = mcp_answer(&outcome.stdout, id);
        assert_eq!(answer["result"]["isError"], json!(false), "{answer}");
    }
    assert_eq!(outcome.config_calls, [ConfigCall::Current]);
    assert_eq!(
        factories_called(&outcome),
        [
            "environment",
            "log receiver",
            "config",
            "format",
            "embedding",
            "index",
            "collections",
            "query",
            "ingests",
        ]
    );
}

#[test]
fn the_mcp_settings_apply_to_the_mcp_server() {
    let mut setup = Setup::new();
    setup.config = TestConfig::new().on_current(|| {
        Ok(settings_with(|settings| {
            settings.mcp_show_version = false;
            settings.get_mcp_limit_bytes = 4;
        }))
    });
    setup.collections = TestCollections::with(vec![raw_collection("notes")]);
    setup.query = TestQuery::new().on_get_document(|_, _, _| Ok("12345".to_owned()));
    setup.stdin = mcp_requests(&[(
        1,
        "get_document",
        json!({ "collection": "notes", "key": "a.md" }),
    )]);

    let outcome = run(&["mcp"], setup);

    assert_eq!(outcome.code, ExitCode::SUCCESS, "{}", outcome.stderr);
    assert_eq!(
        mcp_answer(&outcome.stdout, 0)["result"]["serverInfo"]["version"],
        json!("mdya")
    );
    let error = &mcp_answer(&outcome.stdout, 1)["result"]["structuredContent"];
    assert_eq!(error["code"], json!("output_too_large"), "{error}");
    assert_eq!(error["details"]["limit_bytes"], json!(4), "{error}");
}

#[test]
fn an_mcp_exchange_that_cannot_start_ends_with_the_error() {
    let outcome = run(&["mcp"], Setup::new());

    assert_eq!(outcome.code, ExitCode::from(1));
    assert!(
        outcome
            .stderr
            .starts_with("Error: the connection with the MCP client cannot be started"),
        "{}",
        outcome.stderr
    );
}

#[test]
fn an_address_that_cannot_be_listened_on_ends_the_mcp_server_with_the_error() {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = taken.local_addr().unwrap().to_string();

    let outcome = run(&["mcp", "--http", "--address", &address], Setup::new());

    assert_eq!(outcome.code, ExitCode::from(1));
    assert!(
        outcome
            .stderr
            .starts_with(&format!("Error: cannot listen on {address}")),
        "{}",
        outcome.stderr
    );
}

// The logs and the colors, more

#[test]
fn no_color_after_the_end_of_the_options_is_not_the_option() {
    let mut setup = Setup::new();
    setup.stderr_is_terminal = true;

    let outcome = run(&["search", "--", "--no-color"], setup);

    assert!(outcome.records.log_settings[0].0);
}

#[test]
fn a_directive_in_rust_log_that_is_not_valid_is_ignored_with_a_warning() {
    let mut setup = Setup::new();
    setup.env = vec![("RUST_LOG", "loud,info")];

    let (outcome, logs) =
        crate::test_support::log_receiver::capture(|| run(&["config", "list"], setup));

    assert_eq!(outcome.code, ExitCode::SUCCESS, "{}", outcome.stderr);
    let warning = logs
        .iter()
        .find(|log| log.message.contains("RUST_LOG"))
        .unwrap();
    assert_eq!(warning.level, tracing::Level::WARN);
    assert!(
        warning
            .fields
            .iter()
            .any(|(name, value)| name == "directive" && value == "loud"),
        "{warning:?}"
    );
}

#[test]
fn the_progress_is_drawn_in_place_only_on_a_terminal_that_can_draw_it() {
    let env = |term: Option<&str>| {
        Environment(
            term.map(|term| (OsString::from("TERM"), OsString::from(term)))
                .into_iter()
                .collect(),
        )
    };

    assert!(progress_terminal(&env(Some("xterm")), true).is_some());
    assert!(progress_terminal(&env(Some("xterm")), false).is_none());
    assert!(progress_terminal(&env(Some("dumb")), true).is_none());
    // Outside Windows, a terminal without `TERM` cannot be drawn on.
    assert_eq!(progress_terminal(&env(None), true).is_some(), cfg!(windows));
}

#[cfg(unix)]
#[test]
fn an_hf_token_that_is_not_unicode_is_no_token() {
    use std::os::unix::ffi::OsStringExt;

    let env = Environment(vec![(
        OsString::from("HF_TOKEN"),
        OsString::from_vec(vec![0x68, 0xff]),
    )]);

    assert_eq!(hf_token(&env), None);
}

// Small parts

#[test]
fn an_output_size_limit_of_0_applies_none() {
    assert_eq!(size_limit(0), None);
    assert_eq!(size_limit(1024), Some(1024));
}

#[test]
fn an_environment_variable_is_found_by_its_name() {
    let env = Environment(vec![
        (OsString::from("TERM"), OsString::from("xterm")),
        (OsString::from("term"), OsString::from("other")),
    ]);

    let found = env.get("TERM").and_then(|value| value.to_str());

    if cfg!(windows) {
        // Windows does not tell the case of the names apart; the last wins.
        assert_eq!(found, Some("other"));
    } else {
        assert_eq!(found, Some("xterm"));
    }
}
