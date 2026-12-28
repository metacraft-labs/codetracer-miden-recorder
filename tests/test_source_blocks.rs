//! Static MASM block structure: `end` closes a procedure only at that
//! procedure's depth, and a comment on a `proc` line does not hide locals.
//!
//! These tests record through the production entry point and decode the
//! `.ct` bundle with `ct-print`. A missing `ct-print` is a hard failure.

use std::path::PathBuf;
use std::process::Command;

use codetracer_miden_recorder::tracer::{CallKind, parse_call_kinds};

fn ct_print_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("codetracer-trace-format-nim")
        .join(format!("ct-print{}", std::env::consts::EXE_SUFFIX))
}

fn require_ct_print(test_name: &str) -> PathBuf {
    let path = ct_print_path();
    assert!(
        path.is_file(),
        "{test_name} requires ct-print at {} — build it from the \
         codetracer-trace-format-nim sibling (see Justfile prepare-ci)",
        path.display()
    );
    path
}

fn record_source_and_dump(test_name: &str, file_name: &str, source: &str) -> serde_json::Value {
    let ct_print = require_ct_print(test_name);
    let tmp_dir = tempfile::tempdir().expect("tempdir");
    let source_path = tmp_dir.path().join(file_name);
    std::fs::write(&source_path, source).expect("write temporary MASM source");
    let out_dir = tmp_dir.path().join("traces");
    std::fs::create_dir_all(&out_dir).expect("create traces dir");
    codetracer_miden_recorder::recorder::record(&source_path, &out_dir)
        .unwrap_or_else(|e| panic!("{test_name}: recorder::record failed: {e}"));

    let ct_files: Vec<_> = std::fs::read_dir(&out_dir)
        .expect("read out_dir")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "ct"))
        .collect();
    assert_eq!(
        ct_files.len(),
        1,
        "{test_name}: expected one .ct container in {}",
        out_dir.display()
    );

    let output = Command::new(&ct_print)
        .args(["--full", "--strip-paths"])
        .arg(&ct_files[0])
        .output()
        .unwrap_or_else(|e| panic!("{test_name}: failed to run ct-print: {e}"));
    assert!(
        output.status.success(),
        "{test_name}: ct-print --full failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let doc: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("ct-print --full should emit valid JSON");
    let events = doc["events"].as_array().expect("events array");
    assert!(
        !events.is_empty(),
        "{test_name}: recording produced no events"
    );
    doc
}

fn event_functions(doc: &serde_json::Value, kind: &str) -> Vec<String> {
    doc["events"]
        .as_array()
        .expect("events array")
        .iter()
        .filter(|e| e["kind"] == kind)
        .map(|e| {
            e["function"]
                .as_str()
                .unwrap_or_else(|| panic!("{kind} missing function"))
                .to_string()
        })
        .collect()
}

/// Parent of each entered frame, reconstructed from nested call_entry /
/// call_exit events.
fn call_parents(doc: &serde_json::Value) -> Vec<(String, Option<String>)> {
    let mut stack: Vec<String> = Vec::new();
    let mut parents = Vec::new();
    for event in doc["events"].as_array().expect("events array") {
        match event["kind"].as_str() {
            Some("call_entry") => {
                let name = event["function"]
                    .as_str()
                    .expect("call_entry.function")
                    .to_string();
                parents.push((name.clone(), stack.last().cloned()));
                stack.push(name);
            }
            Some("call_exit") => {
                stack.pop();
            }
            _ => {}
        }
    }
    parents
}

fn sibling_call_source(block: &str) -> String {
    format!(
        "\
proc.foo.0
    push.11 drop
end

proc.bar.0
    push.22 drop
end

begin
{block}
    exec.foo
    exec.bar
end
"
    )
}

fn assert_foo_and_bar_are_siblings(test_name: &str, source: &str) {
    let doc = record_source_and_dump(test_name, "sibling_after_block.masm", source);
    let calls = event_functions(&doc, "call_entry");
    let exits = event_functions(&doc, "call_exit");
    assert!(
        calls.iter().any(|n| n == "#exec::foo"),
        "{test_name}: recording never entered foo; calls={calls:?}"
    );
    assert!(
        calls.iter().any(|n| n == "#exec::bar"),
        "{test_name}: recording never entered bar; calls={calls:?}"
    );
    assert_eq!(
        calls,
        vec![
            "<toplevel>".to_string(),
            "#exec::#main".to_string(),
            "#exec::foo".to_string(),
            "#exec::bar".to_string(),
        ],
        "{test_name}: call_entry order"
    );
    assert_eq!(
        exits,
        vec![
            "#exec::foo".to_string(),
            "#exec::bar".to_string(),
            "#exec::#main".to_string(),
            "<toplevel>".to_string(),
        ],
        "{test_name}: foo and bar must exit as siblings under #main, not nested"
    );

    let parents = call_parents(&doc);
    let foo_parent = parents
        .iter()
        .find(|(name, _)| name == "#exec::foo")
        .map(|(_, parent)| parent.clone())
        .expect("foo parent");
    let bar_parent = parents
        .iter()
        .find(|(name, _)| name == "#exec::bar")
        .map(|(_, parent)| parent.clone())
        .expect("bar parent");
    assert_eq!(
        foo_parent.as_deref(),
        Some("#exec::#main"),
        "{test_name}: foo parent"
    );
    assert_eq!(
        bar_parent.as_deref(),
        Some("#exec::#main"),
        "{test_name}: bar must be a sibling of foo under #main, got parent {bar_parent:?}"
    );
}

fn assert_main_calls_foo_and_bar(source: &str) {
    let kinds = parse_call_kinds(source);
    let main = kinds.get("#main").expect("#main in parse_call_kinds graph");
    assert_eq!(
        main.get("foo"),
        Some(&CallKind::Exec),
        "parse_call_kinds must see exec.foo after the block; graph={kinds:?}"
    );
    assert_eq!(
        main.get("bar"),
        Some(&CallKind::Exec),
        "parse_call_kinds must see exec.bar after the block; graph={kinds:?}"
    );
}

const IF_BLOCK: &str = "\
    push.1
    if.true
        drop
    end # closes the if, not the procedure
";

const WHILE_BLOCK: &str = "\
    push.0
    while.true
        push.0
    end
";

const REPEAT_BLOCK: &str = "\
    repeat.1
        nop
    end
";

const NESTED_BLOCK: &str = "\
    push.1
    if.true
        push.0
        while.true
            push.0
        end
        drop
    else
        drop
    end
";

/// The begin body, including a one-line `if` and both calls, on one line.
/// Whole-line matching never opens `#main` for this form.
const ONE_LINE_BEGIN: &str = "begin push.1 if.true drop else nop end exec.foo exec.bar end\n";

#[test]
fn test_call_tree_keeps_siblings_after_if_block() {
    let source = sibling_call_source(IF_BLOCK);
    assert_foo_and_bar_are_siblings("test_call_tree_keeps_siblings_after_if_block", &source);
}

#[test]
fn test_call_tree_keeps_siblings_after_while_block() {
    let source = sibling_call_source(WHILE_BLOCK);
    assert_foo_and_bar_are_siblings("test_call_tree_keeps_siblings_after_while_block", &source);
}

#[test]
fn test_call_tree_keeps_siblings_after_repeat_block() {
    let source = sibling_call_source(REPEAT_BLOCK);
    assert_foo_and_bar_are_siblings("test_call_tree_keeps_siblings_after_repeat_block", &source);
}

#[test]
fn test_call_tree_keeps_siblings_after_nested_blocks() {
    let source = sibling_call_source(NESTED_BLOCK);
    assert_foo_and_bar_are_siblings("test_call_tree_keeps_siblings_after_nested_blocks", &source);
}

#[test]
fn test_call_tree_keeps_siblings_after_one_line_block() {
    let source = format!(
        "\
proc.foo.0
    push.11 drop
end

proc.bar.0
    push.22 drop
end

{ONE_LINE_BEGIN}"
    );
    assert_foo_and_bar_are_siblings(
        "test_call_tree_keeps_siblings_after_one_line_block",
        &source,
    );
}

#[test]
fn test_parse_call_kinds_sees_calls_after_if_while_repeat_nested_and_one_line_blocks() {
    for (label, block) in [
        ("if", IF_BLOCK),
        ("while", WHILE_BLOCK),
        ("repeat", REPEAT_BLOCK),
        ("nested", NESTED_BLOCK),
    ] {
        let source = sibling_call_source(block);
        assert_main_calls_foo_and_bar(&source);
        let kinds = parse_call_kinds(&source);
        assert!(
            kinds.contains_key("foo") && kinds.contains_key("bar"),
            "{label}: declared procedures must stay in the kind graph; {kinds:?}"
        );
    }

    let one_line = format!(
        "\
proc.foo.0
    push.11 drop
end

proc.bar.0
    push.22 drop
end

{ONE_LINE_BEGIN}"
    );
    assert_main_calls_foo_and_bar(&one_line);
}

#[test]
fn test_parse_call_kinds_unbalanced_source_does_not_panic() {
    let kinds = parse_call_kinds("proc.foo.0\n    exec.bar\nend\nend\nend\nbegin\n    exec.foo\n");
    let _ = kinds.get("#main");
    let _ = parse_call_kinds("");
    let _ = parse_call_kinds("end\nend\nif.true\n");
}

#[test]
fn test_local0_recorded_when_proc_line_has_a_comment() {
    let source = "\
proc.compute.1 # one local
    push.42 loc_store.0
    loc_load.0
    drop
end

begin
    push.0
    exec.compute
    drop drop
end
";
    let doc = record_source_and_dump(
        "test_local0_recorded_when_proc_line_has_a_comment",
        "commented_proc_locals.masm",
        source,
    );
    let mut saw_local0 = false;
    for event in doc["events"].as_array().expect("events array") {
        if event["kind"] != "step" {
            continue;
        }
        if event["function"].as_str() != Some("#exec::compute") {
            continue;
        }
        for var in event["vars"].as_array().cloned().unwrap_or_default() {
            if var["varname"] == "local[0]" {
                saw_local0 = true;
                assert_eq!(
                    var["value"]["i"].as_i64(),
                    Some(42),
                    "local[0] must carry the stored 42; var={var}"
                );
            }
        }
    }
    assert!(
        saw_local0,
        "recording of proc.compute.1 with a trailing comment must report local[0]"
    );
}
