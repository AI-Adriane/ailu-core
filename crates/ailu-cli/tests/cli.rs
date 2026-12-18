//! Behaviour of the `ailu` binary: exit codes, stdout and stderr of each command,
//! driven through the real executable.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::Value;

static NEXT_FILE: AtomicUsize = AtomicUsize::new(0);

/// A linear graph that touches every node type and both reducers the CLI labels.
const LINEAR: &str = r#"
id: demo
version: 1.0.0
name: Demo
entryNodeId: a
recursionLimit: 7
channels:
  log:
    type: messages
    reducer: append
  score:
    type: number
    reducer: replace
  facts:
    type: object
    reducer: merge
nodes:
  - { id: a, type: action, label: Start }
  - { id: b, type: agent, label: Think }
  - { id: c, type: tool, label: Search }
edges:
  - { id: e1, from: a, to: b, type: default }
  - { id: e2, from: b, to: c, type: default }
"#;

const WITH_GATE: &str = r#"
id: gated
version: 1.0.0
name: Gated
entryNodeId: a
nodes:
  - { id: a, type: action, label: Draft }
  - { id: review, type: human-gate, label: Review }
  - { id: b, type: action, label: Publish }
edges:
  - { id: e1, from: a, to: review, type: default }
  - { id: e2, from: review, to: b, type: default }
"#;

const ROUTED: &str = r#"
id: routed
version: 1.0.0
name: Routed
entryNodeId: a
nodes:
  - { id: a, type: action, label: A }
  - { id: ok, type: action, label: Ok }
  - { id: ko, type: action, label: Ko }
edges:
  - { id: yes, from: a, to: ok, type: conditional, condition: is_ready }
  - { id: no, from: a, to: ko, type: default }
"#;

/// Two nodes that call each other, with a recursion limit the run must exceed.
const ENDLESS_LOOP: &str = r#"
id: loop
version: 1.0.0
name: Loop
entryNodeId: a
recursionLimit: 3
nodes:
  - { id: a, type: action, label: A }
  - { id: b, type: action, label: B }
edges:
  - { id: e1, from: a, to: b, type: default }
  - { id: e2, from: b, to: a, type: default }
"#;

const DUPLICATE_NODE: &str = r#"
id: dup
version: 1.0.0
name: Dup
entryNodeId: n1
nodes:
  - { id: n1, type: action, label: A }
  - { id: n1, type: action, label: B }
"#;

const MISSING_ENTRY: &str = r#"
id: bad
version: 1.0.0
name: Bad
entryNodeId: ghost
nodes:
  - { id: a, type: action, label: A }
"#;

fn write_graph(yaml: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ailu-cli-test-{}-{}",
        std::process::id(),
        NEXT_FILE.fetch_add(1, Ordering::SeqCst)
    ));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("graph.yaml");
    fs::write(&path, yaml).unwrap();
    path
}

fn ailu(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_ailu"))
        .args(args)
        .output()
        .expect("spawn the ailu binary")
}

fn ailu_on(command: &str, yaml: &str, extra: &[&str]) -> Output {
    let path = write_graph(yaml);
    let mut args = vec![command, path.to_str().unwrap()];
    args.extend_from_slice(extra);
    ailu(&args)
}

fn out(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn err(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

fn code(output: &Output) -> i32 {
    output.status.code().expect("exited normally")
}

// --- help and usage errors ----------------------------------------------------------

#[test]
fn help_prints_the_usage_on_stdout_and_exits_zero() {
    for args in [&[][..], &["--help"], &["-h"], &["help"]] {
        let output = ailu(args);
        assert_eq!(code(&output), 0, "{args:?}");
        assert!(
            out(&output).starts_with("ailu — Ailu graph CLI\n"),
            "{args:?}"
        );
        assert!(out(&output).contains("EXIT CODES:"), "{args:?}");
        assert_eq!(err(&output), "", "{args:?}");
    }
}

#[test]
fn a_usage_error_prints_the_message_then_the_usage_on_stderr_and_exits_two() {
    let output = ailu(&["frobnicate"]);
    assert_eq!(code(&output), 2);
    assert_eq!(out(&output), "");
    let stderr = err(&output);
    assert!(
        stderr.starts_with("error: unknown command 'frobnicate'\n\nailu — Ailu graph CLI\n"),
        "{stderr}"
    );
    assert!(stderr.contains("USAGE:"), "{stderr}");
}

#[test]
fn a_file_command_without_a_file_is_a_usage_error_naming_the_command() {
    for command in ["compile", "validate", "inspect", "run"] {
        let output = ailu(&[command]);
        assert_eq!(code(&output), 2, "{command}");
        assert!(
            err(&output).starts_with(&format!(
                "error: {command}: missing required <file> argument\n"
            )),
            "{command}: {}",
            err(&output)
        );
    }
}

#[test]
fn a_flag_where_the_file_is_expected_is_rejected_by_name() {
    for command in ["compile", "validate", "inspect"] {
        let output = ailu(&[command, "--verbose"]);
        assert_eq!(code(&output), 2, "{command}");
        assert!(
            err(&output).starts_with(&format!(
                "error: {command}: expected a file path, got '--verbose'\n"
            )),
            "{command}: {}",
            err(&output)
        );
    }
}

#[test]
fn run_rejects_unknown_flags_extra_arguments_and_a_dangling_input_flag() {
    let output = ailu(&["run", "g.yaml", "--bogus"]);
    assert_eq!(code(&output), 2);
    assert!(err(&output).starts_with("error: run: unknown flag '--bogus'\n"));

    let output = ailu(&["run", "--bogus"]);
    assert_eq!(code(&output), 2);
    assert!(err(&output).starts_with("error: run: unknown flag '--bogus'\n"));

    let output = ailu(&["run", "one.yaml", "two.yaml"]);
    assert_eq!(code(&output), 2);
    assert!(err(&output).starts_with("error: run: unexpected extra argument 'two.yaml'\n"));

    let output = ailu(&["run", "g.yaml", "--input"]);
    assert_eq!(code(&output), 2);
    assert!(err(&output).starts_with("error: run: --input requires a JSON argument\n"));
}

// --- validate and DSL errors --------------------------------------------------------

#[test]
fn validate_prints_valid_for_a_sound_graph() {
    let output = ailu_on("validate", LINEAR, &[]);
    assert_eq!(code(&output), 0);
    assert_eq!(out(&output), "valid\n");
    assert_eq!(err(&output), "");
}

#[test]
fn a_dsl_validation_failure_lists_each_diagnostic_on_stderr_and_exits_one() {
    for command in ["compile", "validate", "inspect", "run"] {
        let output = ailu_on(command, MISSING_ENTRY, &[]);
        assert_eq!(code(&output), 1, "{command}");
        assert!(!out(&output).contains("valid\n"), "{command}");
        let stderr = err(&output);
        assert!(
            stderr.starts_with("graph validation failed:\n  - "),
            "{command}: {stderr}"
        );
        assert!(
            stderr.contains("Entry node 'ghost' does not exist."),
            "{command}: {stderr}"
        );
    }
}

#[test]
fn a_structural_failure_names_the_code_the_message_and_the_path() {
    let output = ailu_on("validate", DUPLICATE_NODE, &[]);
    assert_eq!(code(&output), 1);
    assert_eq!(out(&output), "");
    let stderr = err(&output);
    assert!(
        stderr.starts_with("graph structural validation failed:\n  - DuplicateNodeId: "),
        "{stderr}"
    );
}

#[test]
fn a_yaml_syntax_error_is_reported_as_a_parse_error() {
    let output = ailu_on("validate", "id: g\nnodes: [ {id: n1", &[]);
    assert_eq!(code(&output), 1);
    assert!(
        err(&output).starts_with("YAML parse error: "),
        "{}",
        err(&output)
    );
}

#[test]
fn a_missing_file_is_reported_with_its_path_and_exits_one() {
    for command in ["compile", "validate", "inspect", "run"] {
        let output = ailu(&[command, "/nonexistent-ailu-dir/graph.yaml"]);
        assert_eq!(code(&output), 1, "{command}");
        assert_eq!(out(&output), "", "{command}");
        assert!(
            err(&output).starts_with("/nonexistent-ailu-dir/graph.yaml: "),
            "{command}: {}",
            err(&output)
        );
    }
}

// --- inspect ------------------------------------------------------------------------

#[test]
fn inspect_prints_the_summary_of_every_section() {
    let output = ailu_on("inspect", LINEAR, &[]);
    assert_eq!(code(&output), 0);
    assert_eq!(err(&output), "");
    assert_eq!(
        out(&output),
        "Graph: Demo (demo)\n\
         Version: 1.0.0\n\
         Entry node: a\n\
         Recursion limit: 7\n\
         \n\
         Channels (3):\n\
         \x20 - facts: object (reducer: merge)\n\
         \x20 - log: messages (reducer: append)\n\
         \x20 - score: number (reducer: replace)\n\
         \n\
         Nodes (3):\n\
         \x20 - a [action] \"Start\"\n\
         \x20 - b [agent] \"Think\"\n\
         \x20 - c [tool] \"Search\"\n\
         \n\
         Edges (2):\n\
         \x20 - e1: a -> b [default]\n\
         \x20 - e2: b -> c [default]\n"
    );
}

#[test]
fn inspect_marks_none_for_missing_channels_and_omits_the_recursion_limit() {
    let output = ailu_on("inspect", WITH_GATE, &[]);
    assert_eq!(code(&output), 0);
    let stdout = out(&output);
    assert!(stdout.contains("Channels (0):\n  (none)\n"), "{stdout}");
    assert!(!stdout.contains("Recursion limit"), "{stdout}");
    assert!(
        stdout.contains("  - review [human-gate] \"Review\"\n"),
        "{stdout}"
    );
}

#[test]
fn inspect_shows_the_condition_name_only_on_conditional_edges() {
    let output = ailu_on("inspect", ROUTED, &[]);
    assert_eq!(code(&output), 0);
    let stdout = out(&output);
    assert!(
        stdout.contains("  - yes: a -> ok [conditional] when `is_ready`\n"),
        "{stdout}"
    );
    assert!(stdout.contains("  - no: a -> ko [default]\n"), "{stdout}");
}

// --- run ----------------------------------------------------------------------------

#[test]
fn run_walks_the_graph_streams_the_journal_on_stderr_and_prints_the_final_state() {
    let output = ailu_on("run", LINEAR, &[]);
    assert_eq!(code(&output), 0);
    assert_eq!(
        err(&output),
        "node_started   a\n\
         node_completed a\n\
         node_started   b\n\
         node_completed b\n\
         node_started   c\n\
         node_completed c\n\
         run_completed\n"
    );
    let state: Value = serde_json::from_str(&out(&output)).unwrap();
    assert_eq!(state["status"], "completed");
    assert_eq!(state["graphId"], "demo");
    assert!(
        state["runId"].as_str().unwrap().starts_with("cli-run:"),
        "{state}"
    );
}

#[test]
fn run_seeds_the_channels_from_the_input_flag_in_both_spellings() {
    for args in [
        &["--input", r#"{"topic":"rust"}"#][..],
        &[r#"--input={"topic":"rust"}"#],
    ] {
        let output = ailu_on("run", LINEAR, args);
        assert_eq!(code(&output), 0, "{args:?}: {}", err(&output));
        let state: Value = serde_json::from_str(&out(&output)).unwrap();
        assert_eq!(state["channels"]["topic"], "rust", "{args:?}");
    }
}

#[test]
fn a_blank_input_starts_the_run_with_no_seeded_channel() {
    let output = ailu_on("run", LINEAR, &["--input", "  "]);
    assert_eq!(code(&output), 0, "{}", err(&output));
    let state: Value = serde_json::from_str(&out(&output)).unwrap();
    assert!(state["channels"].get("topic").is_none());
}

#[test]
fn run_rejects_an_input_that_is_not_a_json_object_naming_what_it_got() {
    for (input, kind) in [
        ("null", "null"),
        ("true", "a boolean"),
        ("42", "a number"),
        (r#""text""#, "a string"),
        ("[1,2]", "an array"),
    ] {
        let output = ailu_on("run", LINEAR, &["--input", input]);
        assert_eq!(code(&output), 1, "{input}");
        assert_eq!(out(&output), "", "{input}");
        assert_eq!(
            err(&output),
            format!("--input must be a JSON object, got {kind}\n"),
            "{input}"
        );
    }
}

#[test]
fn run_reports_malformed_input_json_and_never_starts_the_run() {
    let output = ailu_on("run", LINEAR, &["--input", "{not json"]);
    assert_eq!(code(&output), 1);
    assert_eq!(out(&output), "");
    assert!(
        err(&output).starts_with("invalid --input JSON: "),
        "{}",
        err(&output)
    );
    assert!(!err(&output).contains("node_started"), "{}", err(&output));
}

#[test]
fn a_human_gate_suspends_the_run_and_exits_zero() {
    let output = ailu_on("run", WITH_GATE, &[]);
    assert_eq!(code(&output), 0);
    assert_eq!(
        err(&output),
        "node_started   a\n\
         node_completed a\n\
         node_started   review\n\
         run_suspended  review (human-gate)\n\
         run suspended at node 'review' (awaiting human gate)\n"
    );
    let state: Value = serde_json::from_str(&out(&output)).unwrap();
    assert_eq!(state["status"], "suspended");
    assert_eq!(state["currentNodeId"], "review");
}

#[test]
fn exceeding_the_recursion_limit_reports_a_run_error_and_exits_one() {
    let output = ailu_on("run", ENDLESS_LOOP, &[]);
    assert_eq!(code(&output), 1, "stderr: {}", err(&output));
    assert_eq!(out(&output), "");
    assert!(
        err(&output).contains("run error: recursion limit exceeded for run 'cli-run:"),
        "{}",
        err(&output)
    );
}
