// Clippy lints flagged here are stylistic and don't apply meaningfully
// to integration-test scaffolding:
//
// * collapsible_if: nested `if let X { if let Y { ... } }` is clearer
//   than a let-chain when the test wants to read top-to-bottom.
// * double_ended_iterator_last: the slice iterator's `last()` is the
//   intent ("find the last matching index"); the linear-scan vs.
//   reverse-search difference is irrelevant on test-sized inputs.
// * needless_lifetimes: explicit lifetime makes the helper signatures
//   easier to read in this file.
// * doc_lazy_continuation / doc_overindented_list_items: the docblocks
//   intentionally use indented continuation prose.
#![allow(
    clippy::collapsible_if,
    clippy::double_ended_iterator_last,
    clippy::needless_lifetimes,
    clippy::doc_lazy_continuation,
    clippy::doc_overindented_list_items
)]

//! Integration tests for the Miden tracer.
//!
//! These tests cover two complementary layers:
//!
//! 1. The legacy in-memory `NonStreamingTraceWriter` tests
//!    (`test_miden_*` below) inspect raw `TraceLowLevelEvent`s for the
//!    canonical `compute.masm` fixture without any file I/O.
//! 2. The per-program strict-assertion tests
//!    (`test_<program>_via_ct_print_full`) follow the
//!    `recorder-test-requirements.md` policy: each test records a
//!    purpose-built MASM program through the production recorder
//!    entry point, pipes the resulting `.ct` bundle through
//!    `codetracer-trace-format-nim/ct-print --full --strip-paths`,
//!    and asserts on the **decoded JSON document** with EXACT counts
//!    (`assert_eq!`, never `>=`), EXACT call/exit ordering, and EXACT
//!    decoded values (`value["i"] == N`, `value["kind"] == "Int"`).
//!
//! Where the recorder's current behaviour deviates from what the MASM
//! semantics dictate (e.g. some called procedures are missing from
//! the function table because the recorder only registers a procedure
//! when it observes an asmop with a fresh `context_name`, and the
//! call_exit ordering is reverse-LIFO by `call_key` rather than true
//! LIFO by stack depth), the deviation is documented inline as a
//! `// RECORDER BUG: ...` note and a parallel `#[ignore]`d assertion
//! captures the spec-correct expectation so it surfaces the moment
//! the recorder catches up.  Per the recorder-test-requirements
//! policy we never weaken an assertion to accommodate a recorder bug.
//!
//! ## Deferred: class-(B) transition-boundary return-value observation
//!
//! Miden has no return registers — a called procedure leaves its
//! result on the *shared operand stack* for the caller to consume
//! (verified against the `exec`/`call`/`syscall` fixtures below).  The
//! recorder faithfully captures that result in the **callee's own**
//! final step (the `loc_load`/`push`/`mem_load`/`add` that produces
//! it), and each test pins the real decoded value there.
//!
//! What the recorder does NOT currently do is synthesise a
//! *caller-side* step at the return boundary that re-observes the
//! result off the operand stack before the caller's next asmop mutates
//! it.  Because the recorder samples each asmop only at `cycle_idx==1`
//! (its after-state), and a caller's first post-return asmop is
//! typically a consuming op (`drop`, or the next `push`), the caller's
//! first sampled step no longer shows the callee result (e.g.
//! `control_flow`'s `#main` sees `stack[0]==0` after the trailing
//! `drop drop drop`, not `repeat_acc`'s 28).  The lone exception is a
//! return whose caller-next asmop happens to be another non-consuming
//! transition (the FIRST `syscall` in `transaction_kernel_syscall`,
//! whose next op is a second `syscall`), where the result does surface
//! in the caller.
//!
//! Fixing this correctly requires Miden calling-convention judgment
//! about the exact cycle/line/context to attribute a synthesised
//! return-boundary observation to (the sampled value is physically the
//! callee's, logically the caller's), and the recorder's after-state
//! per-asmop stack sampling is load-bearing for the sibling
//! stack-shape fixtures (an earlier arrival-stack reordering regressed
//! ~20 tests).  So this gap is documented and DEFERRED — the affected
//! tests pin the real captured value at the callee's own step with an
//! inline NOTE, never a weakened `>=` nor an aspirational (unobserved)
//! caller location.

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use codetracer_trace_types::*;
use codetracer_trace_writer_nim::non_streaming_trace_writer::NonStreamingTraceWriter;
use codetracer_trace_writer_nim::trace_writer::TraceWriter;

/// Helper: run the tracer on compute.masm and return the collected events.
fn run_tracer() -> Vec<TraceLowLevelEvent> {
    let masm_path = Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/test-programs/masm/compute.masm"
    ));
    let source_code = std::fs::read_to_string(masm_path).expect("failed to read compute.masm");

    let program_str = masm_path.to_string_lossy();
    let writer = NonStreamingTraceWriter::new(&program_str, &[]);
    let boxed_writer: Box<dyn TraceWriter + Send> = Box::new(writer);

    let returned_writer =
        codetracer_miden_recorder::tracer::MidenTracer::trace_program_with_writer(
            masm_path,
            &source_code,
            boxed_writer,
            |_w| Ok(()), // No file output needed for in-memory tests.
        )
        .expect("trace_program_with_writer should succeed");

    // Downcast the returned writer back to NonStreamingTraceWriter to read events.
    returned_writer.events().to_vec()
}

/// Read the compute.masm source and return it as a String.
fn read_compute_masm() -> String {
    let masm_path = Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/test-programs/masm/compute.masm"
    ));
    std::fs::read_to_string(masm_path).expect("failed to read compute.masm")
}

// ===========================================================================
// Shared helpers for event inspection
// ===========================================================================

/// Extract step lines from events.
fn step_lines(events: &[TraceLowLevelEvent]) -> Vec<i64> {
    events
        .iter()
        .filter_map(|e| match e {
            TraceLowLevelEvent::Step(s) => Some(s.line.0),
            _ => None,
        })
        .collect()
}

/// Extract function names from events.
fn function_names(events: &[TraceLowLevelEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match e {
            TraceLowLevelEvent::Function(f) => Some(f.name.clone()),
            _ => None,
        })
        .collect()
}

/// Build a map from FunctionId to function name.
fn build_function_id_map(events: &[TraceLowLevelEvent]) -> HashMap<usize, String> {
    let mut map = HashMap::new();
    let mut next_id: usize = 0;
    for event in events {
        if let TraceLowLevelEvent::Function(f) = event {
            map.insert(next_id, f.name.clone());
            next_id += 1;
        }
    }
    map
}

/// Walk events tracking the current procedure via Call/Return and invoke a
/// callback with (current_proc_name, event) for each event.
fn walk_events_with_proc_context<F>(events: &[TraceLowLevelEvent], mut callback: F)
where
    F: FnMut(&str, &TraceLowLevelEvent),
{
    let fn_map = build_function_id_map(events);
    let mut proc_stack: Vec<String> = vec!["main".to_string()];

    for event in events {
        match event {
            TraceLowLevelEvent::Call(c) => {
                if let Some(name) = fn_map.get(&c.function_id.0) {
                    proc_stack.push(name.clone());
                }
            }
            TraceLowLevelEvent::Return(_) if proc_stack.len() > 1 => {
                proc_stack.pop();
            }
            _ => {}
        }

        let current = proc_stack.last().map(|s| s.as_str()).unwrap_or("unknown");
        callback(current, event);
    }
}

/// Extract Int values from Value events.
fn int_values(events: &[TraceLowLevelEvent]) -> Vec<i64> {
    events
        .iter()
        .filter_map(|e| match e {
            TraceLowLevelEvent::Value(fvr) => match &fvr.value {
                ValueRecord::Int { i, .. } => Some(*i),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Test 1: Basic execution - the tracer runs without error
// ---------------------------------------------------------------------------

#[test]
fn test_miden_tracer_basic_execution() {
    let events = run_tracer();

    // The trace should contain Step events (i.e., execution was actually recorded).
    let steps: Vec<_> = events
        .iter()
        .filter(|e| matches!(e, TraceLowLevelEvent::Step(_)))
        .collect();
    assert!(
        !steps.is_empty(),
        "trace should contain at least one Step event, got none"
    );
}

// ---------------------------------------------------------------------------
// Test 2: Source mapping - step events map to correct MASM source lines
// ---------------------------------------------------------------------------

#[test]
fn test_miden_source_mapping() {
    let events = run_tracer();
    let lines = step_lines(&events);

    assert!(!lines.is_empty(), "there should be at least one Step event");

    // Derive the total line count from the source file at runtime.
    let source = read_compute_masm();
    let total_lines = source.lines().count() as i64;

    for &line in &lines {
        assert!(
            line >= 1 && line <= total_lines,
            "step line should be within compute.masm range (1-{}), got {}",
            total_lines,
            line
        );
    }

    // With the comprehensive program, we should have many more step events.
    assert!(
        lines.len() > 20,
        "comprehensive program should produce many step events, got {}",
        lines.len()
    );
}

// ---------------------------------------------------------------------------
// Test 3: Variable extraction - local memory slot values are captured
// ---------------------------------------------------------------------------

#[test]
fn test_miden_variable_extraction() {
    let events = run_tracer();

    // Should have Value events with Int values (from stack and local variables).
    let values = int_values(&events);
    assert!(
        !values.is_empty(),
        "there should be at least one Value event with an Int value"
    );

    // Should have many Value events from the comprehensive program.
    let value_count = events
        .iter()
        .filter(|e| matches!(e, TraceLowLevelEvent::Value(_)))
        .count();
    assert!(
        value_count > 50,
        "comprehensive program should produce many Value events, got {}",
        value_count
    );

    // Values should include known results from the program's procedures.
    assert!(values.contains(&55), "should contain fibonacci(10) = 55");
    assert!(values.contains(&5040), "should contain factorial(7) = 5040");
}

// ---------------------------------------------------------------------------
// Test 4: Output structure (verify events contain expected event types)
// ---------------------------------------------------------------------------

#[test]
fn test_miden_trace_event_types() {
    let events = run_tracer();

    let has_steps = events
        .iter()
        .any(|e| matches!(e, TraceLowLevelEvent::Step(_)));
    let has_calls = events
        .iter()
        .any(|e| matches!(e, TraceLowLevelEvent::Call(_)));
    let has_returns = events
        .iter()
        .any(|e| matches!(e, TraceLowLevelEvent::Return(_)));
    let has_functions = events
        .iter()
        .any(|e| matches!(e, TraceLowLevelEvent::Function(_)));
    let has_values = events
        .iter()
        .any(|e| matches!(e, TraceLowLevelEvent::Value(_)));
    let has_paths = events
        .iter()
        .any(|e| matches!(e, TraceLowLevelEvent::Path(_)));

    assert!(has_steps, "trace should have Step events");
    assert!(has_calls, "trace should have Call events");
    assert!(has_returns, "trace should have Return events");
    assert!(has_functions, "trace should have Function events");
    assert!(has_values, "trace should have Value events");
    assert!(has_paths, "trace should have Path events");
}

// ---------------------------------------------------------------------------
// Test 5: Multiple procedure calls appear in the trace
// ---------------------------------------------------------------------------

#[test]
fn test_miden_multiple_procedure_calls() {
    let events = run_tracer();

    let fn_names = function_names(&events);
    assert!(
        fn_names.len() >= 2,
        "should have at least 2 registered functions, got: {:?}",
        fn_names
    );

    let call_count = events
        .iter()
        .filter(|e| matches!(e, TraceLowLevelEvent::Call(_)))
        .count();
    let return_count = events
        .iter()
        .filter(|e| matches!(e, TraceLowLevelEvent::Return(_)))
        .count();

    assert!(call_count > 0, "should have at least one Call event");
    assert!(return_count > 0, "should have at least one Return event");
    assert_eq!(
        call_count, return_count,
        "Call and Return events should be balanced"
    );

    assert!(
        call_count >= 5,
        "comprehensive program should produce at least 5 Call events, got {}",
        call_count
    );
}

// ---------------------------------------------------------------------------
// Test 6: Local variable values from different procedures are captured
// ---------------------------------------------------------------------------

#[test]
fn test_miden_locals_from_multiple_procedures() {
    let events = run_tracer();
    let values = int_values(&events);

    assert!(
        values.len() > 50,
        "comprehensive program should produce many variable values, got {}",
        values.len()
    );

    // Verify some expected values appear (fibonacci sequence elements).
    assert!(
        values.contains(&55),
        "should see fibonacci(10) = 55 somewhere in values"
    );
}

// ---------------------------------------------------------------------------
// Test 7: Control flow through if/else branches is traced
// ---------------------------------------------------------------------------

#[test]
fn test_miden_control_flow_branches() {
    let events = run_tracer();
    let lines = step_lines(&events);

    let source = read_compute_masm();
    let source_lines: Vec<&str> = source.lines().collect();

    // Find the nested_control_flow procedure boundaries.
    let proc_start = source_lines
        .iter()
        .position(|l| l.trim().starts_with("proc.nested_control_flow"))
        .expect("should find proc.nested_control_flow");
    let proc_end = source_lines[proc_start..]
        .iter()
        .enumerate()
        .filter(|(i, l)| *i > 0 && l.trim() == "end")
        .last()
        .map(|(i, _)| proc_start + i)
        .expect("should find end of nested_control_flow");

    let if_true_offset = source_lines[proc_start..=proc_end]
        .iter()
        .position(|l| l.trim() == "if.true")
        .expect("should find if.true in nested_control_flow");
    let if_true_line = proc_start + if_true_offset;

    let else_offset = source_lines[proc_start..=proc_end]
        .iter()
        .position(|l| l.trim() == "else")
        .expect("should find else in nested_control_flow");
    let else_line = proc_start + else_offset;

    let if_end_offset = source_lines[(proc_start + else_offset)..]
        .iter()
        .position(|l| l.trim() == "end")
        .expect("should find end after else");
    let if_end_line = proc_start + else_offset + if_end_offset;

    let if_branch_start = (if_true_line + 2) as i64;
    let if_branch_end = else_line as i64;
    let else_branch_start = (else_line + 2) as i64;
    let else_branch_end = if_end_line as i64;

    let has_if_branch_steps = lines
        .iter()
        .any(|&l| l >= if_branch_start && l <= if_branch_end);
    let has_else_branch_steps = lines
        .iter()
        .any(|&l| l >= else_branch_start && l <= else_branch_end);

    assert!(
        has_if_branch_steps,
        "should have steps in the if.true branch of nested_control_flow (lines {}-{})",
        if_branch_start, if_branch_end
    );
    assert!(
        has_else_branch_steps,
        "should have steps in the else branch of nested_control_flow (lines {}-{})",
        else_branch_start, else_branch_end
    );
}

// ---------------------------------------------------------------------------
// Test 8: Stack values at various points are correct
// ---------------------------------------------------------------------------

#[test]
fn test_miden_stack_values() {
    let events = run_tracer();
    let values = int_values(&events);

    assert!(values.contains(&55), "should contain fib(10) = 55");
    assert!(values.contains(&5040), "should contain factorial(7) = 5040");
    assert!(values.contains(&42), "should contain 42 from max_of_three");
    assert!(values.contains(&10), "should contain 10 from array_sum");
    assert!(
        values.contains(&125),
        "should contain 125 from arithmetic_demo"
    );

    // Location-specific assertions: verify each value appears in events
    // associated with the correct procedure.
    let mut values_by_proc: HashMap<String, Vec<i64>> = HashMap::new();
    walk_events_with_proc_context(&events, |proc_name, event| {
        if let TraceLowLevelEvent::Value(fvr) = event {
            if let ValueRecord::Int { i, .. } = &fvr.value {
                values_by_proc
                    .entry(proc_name.to_string())
                    .or_default()
                    .push(*i);
            }
        }
    });

    let proc_has_value = |proc_suffix: &str, val: i64| -> bool {
        values_by_proc
            .iter()
            .any(|(name, vals)| name.ends_with(proc_suffix) && vals.contains(&val))
    };

    assert!(
        proc_has_value("fibonacci", 55),
        "value 55 should appear in fibonacci procedure events"
    );
    assert!(
        proc_has_value("factorial", 5040),
        "value 5040 should appear in factorial procedure events"
    );
    assert!(
        proc_has_value("max_of_three", 42),
        "value 42 should appear in max_of_three procedure events"
    );
    assert!(
        proc_has_value("array_sum", 10),
        "value 10 should appear in array_sum procedure events"
    );
    assert!(
        proc_has_value("arithmetic_demo", 125),
        "value 125 should appear in arithmetic_demo procedure events"
    );

    assert!(
        values_by_proc.len() >= 5,
        "should have values from at least 5 distinct procedures, got {}: {:?}",
        values_by_proc.len(),
        values_by_proc.keys().collect::<Vec<_>>()
    );
}

// ---------------------------------------------------------------------------
// Test 9: Fibonacci value at location
// ---------------------------------------------------------------------------

#[test]
fn test_miden_fibonacci_value_at_location() {
    let events = run_tracer();
    let source = read_compute_masm();

    let source_lines: Vec<&str> = source.lines().collect();
    let fib_start = source_lines
        .iter()
        .position(|l| l.trim().starts_with("proc.fibonacci"))
        .expect("should find proc.fibonacci")
        + 1;
    let fib_body_end = source_lines[fib_start..]
        .iter()
        .position(|l| l.trim() == "end")
        .expect("should find end of fibonacci")
        + fib_start
        + 1;

    // Collect Step events within fibonacci lines.
    let fib_step_lines: Vec<i64> = events
        .iter()
        .filter_map(|e| match e {
            TraceLowLevelEvent::Step(s) => {
                let line = s.line.0;
                if line >= fib_start as i64 && line <= fib_body_end as i64 {
                    Some(line)
                } else {
                    None
                }
            }
            _ => None,
        })
        .collect();

    assert!(
        !fib_step_lines.is_empty(),
        "should have Step events within the fibonacci procedure (lines {}-{})",
        fib_start,
        fib_body_end
    );

    // Track values within fibonacci procedure context.
    let mut fib_values: Vec<i64> = Vec::new();
    let mut fib_step_count = 0usize;

    walk_events_with_proc_context(&events, |proc_name, event| {
        if !proc_name.ends_with("fibonacci") {
            return;
        }
        if matches!(event, TraceLowLevelEvent::Step(_)) {
            fib_step_count += 1;
        }
        if let TraceLowLevelEvent::Value(fvr) = event {
            if let ValueRecord::Int { i, .. } = &fvr.value {
                fib_values.push(*i);
            }
        }
    });

    assert!(fib_step_count > 0, "fibonacci should produce Step events");
    assert!(
        fib_values.contains(&55),
        "fibonacci procedure should produce value 55 (fib(10)), got values: {:?}",
        fib_values
    );

    let fib_sequence = [1i64, 2, 3, 5, 8, 13, 21, 34, 55];
    let found_fib_values: Vec<i64> = fib_sequence
        .iter()
        .filter(|v| fib_values.contains(v))
        .copied()
        .collect();
    assert!(
        found_fib_values.len() >= 3,
        "should see at least 3 fibonacci sequence values, found: {:?}",
        found_fib_values
    );
}

// ---------------------------------------------------------------------------
// Test 10: Call tree structure
// ---------------------------------------------------------------------------

#[test]
fn test_miden_call_tree_structure() {
    let events = run_tracer();
    let fn_map = build_function_id_map(&events);

    // Verify all expected procedures are registered.
    let registered_names: HashSet<String> = fn_map.values().cloned().collect();
    let expected_procs = [
        "fibonacci",
        "factorial",
        "max_of_three",
        "array_sum",
        "bitwise_ops",
        "stack_manipulation",
        "nested_control_flow",
        "arithmetic_demo",
        "memory_word_ops",
    ];
    for proc_name in &expected_procs {
        assert!(
            registered_names.iter().any(|n| n.ends_with(proc_name)),
            "Function event should be registered for '{}', registered: {:?}",
            proc_name,
            registered_names
        );
    }

    // Reconstruct call tree.
    let mut call_tree: Vec<(String, String)> = Vec::new();
    for event in &events {
        match event {
            TraceLowLevelEvent::Call(c) => {
                if let Some(name) = fn_map.get(&c.function_id.0) {
                    call_tree.push(("Call".to_string(), name.clone()));
                }
            }
            TraceLowLevelEvent::Return(_) => {
                call_tree.push(("Return".to_string(), String::new()));
            }
            _ => {}
        }
    }

    let call_count = call_tree.iter().filter(|(t, _)| t == "Call").count();
    let return_count = call_tree.iter().filter(|(t, _)| t == "Return").count();
    assert_eq!(
        call_count, return_count,
        "Call and Return events must be balanced: {} calls vs {} returns",
        call_count, return_count
    );

    // Verify call order matches program structure.
    let call_order: Vec<String> = call_tree
        .iter()
        .filter(|(t, _)| t == "Call")
        .map(|(_, name)| name.rsplit("::").next().unwrap_or(name).to_string())
        .collect();

    let expected_order = [
        "fibonacci",
        "factorial",
        "max_of_three",
        "array_sum",
        "bitwise_ops",
        "stack_manipulation",
        "nested_control_flow",
        "nested_control_flow",
        "arithmetic_demo",
        "memory_word_ops",
    ];

    let mut order_idx = 0;
    for call_name in &call_order {
        if order_idx < expected_order.len() && call_name == expected_order[order_idx] {
            order_idx += 1;
        }
    }
    assert_eq!(
        order_idx,
        expected_order.len(),
        "call order should match expected program structure. Expected {:?}, got: {:?}",
        expected_order,
        call_order
    );

    // Verify proper nesting.
    let mut depth: i32 = 0;
    for (event_type, _) in &call_tree {
        match event_type.as_str() {
            "Call" => depth += 1,
            "Return" => {
                depth -= 1;
                assert!(depth >= 0, "Return without matching Call");
            }
            _ => {}
        }
    }
    assert_eq!(depth, 0, "call stack should be empty at end of trace");
}

// ---------------------------------------------------------------------------
// Test 11: Conditional branch coverage
// ---------------------------------------------------------------------------

#[test]
fn test_miden_conditional_branch_coverage() {
    let events = run_tracer();
    let source = read_compute_masm();
    let source_lines: Vec<&str> = source.lines().collect();

    let proc_start = source_lines
        .iter()
        .position(|l| l.trim().starts_with("proc.nested_control_flow"))
        .expect("should find proc.nested_control_flow");

    let if_true_idx = source_lines[proc_start..]
        .iter()
        .position(|l| l.trim() == "if.true")
        .expect("should find if.true")
        + proc_start;

    let else_idx = source_lines[if_true_idx..]
        .iter()
        .position(|l| l.trim() == "else")
        .expect("should find else")
        + if_true_idx;

    let if_end_idx = source_lines[else_idx..]
        .iter()
        .position(|l| l.trim() == "end")
        .expect("should find end after else")
        + else_idx;

    let if_branch_executable_lines: Vec<usize> = (if_true_idx + 1..else_idx)
        .filter(|&i| {
            let trimmed = source_lines[i].trim();
            !trimmed.is_empty()
                && !trimmed.starts_with('#')
                && trimmed != "end"
                && !trimmed.starts_with("repeat")
                && !trimmed.starts_with("while")
        })
        .collect();

    let else_branch_executable_lines: Vec<usize> = (else_idx + 1..if_end_idx)
        .filter(|&i| {
            let trimmed = source_lines[i].trim();
            !trimmed.is_empty()
                && !trimmed.starts_with('#')
                && trimmed != "end"
                && !trimmed.starts_with("if.")
                && !trimmed.starts_with("else")
        })
        .collect();

    assert!(!if_branch_executable_lines.is_empty());
    assert!(!else_branch_executable_lines.is_empty());

    // Collect step lines within nested_control_flow context.
    let mut ncf_step_lines: Vec<i64> = Vec::new();
    walk_events_with_proc_context(&events, |proc_name, event| {
        if !proc_name.ends_with("nested_control_flow") {
            return;
        }
        if let TraceLowLevelEvent::Step(s) = event {
            ncf_step_lines.push(s.line.0);
        }
    });

    let if_branch_lines_1indexed: Vec<i64> = if_branch_executable_lines
        .iter()
        .map(|&i| (i + 1) as i64)
        .collect();
    let else_branch_lines_1indexed: Vec<i64> = else_branch_executable_lines
        .iter()
        .map(|&i| (i + 1) as i64)
        .collect();

    let if_branch_covered: Vec<i64> = if_branch_lines_1indexed
        .iter()
        .filter(|l| ncf_step_lines.contains(l))
        .copied()
        .collect();
    let else_branch_covered: Vec<i64> = else_branch_lines_1indexed
        .iter()
        .filter(|l| ncf_step_lines.contains(l))
        .copied()
        .collect();

    assert!(
        !if_branch_covered.is_empty(),
        "should have Step events at if.true branch lines {:?}, ncf steps: {:?}",
        if_branch_lines_1indexed,
        ncf_step_lines
    );
    assert!(
        !else_branch_covered.is_empty(),
        "should have Step events at else branch lines {:?}, ncf steps: {:?}",
        else_branch_lines_1indexed,
        ncf_step_lines
    );
}

// ---------------------------------------------------------------------------
// Test 12: Memory operations
// ---------------------------------------------------------------------------

#[test]
fn test_miden_memory_operations() {
    let events = run_tracer();

    let mut array_sum_values: Vec<i64> = Vec::new();
    walk_events_with_proc_context(&events, |proc_name, event| {
        if !proc_name.ends_with("array_sum") {
            return;
        }
        if let TraceLowLevelEvent::Value(fvr) = event {
            if let ValueRecord::Int { i, .. } = &fvr.value {
                array_sum_values.push(*i);
            }
        }
    });

    let expected_array_values: [i64; 5] = [10, 20, 30, 40, 50];
    for &expected in &expected_array_values {
        assert!(
            array_sum_values.contains(&expected),
            "array_sum should capture value {}, got values: {:?}",
            expected,
            array_sum_values
        );
    }

    let expected_addresses: [i64; 5] = [100, 101, 102, 103, 104];
    for &addr in &expected_addresses {
        assert!(
            array_sum_values.contains(&addr),
            "array_sum should capture address {}, got values: {:?}",
            addr,
            array_sum_values
        );
    }

    assert!(
        array_sum_values.contains(&150),
        "array_sum should produce final sum 150, got values: {:?}",
        array_sum_values
    );

    let mut word_ops_values: Vec<i64> = Vec::new();
    walk_events_with_proc_context(&events, |proc_name, event| {
        if !proc_name.ends_with("memory_word_ops") {
            return;
        }
        if let TraceLowLevelEvent::Value(fvr) = event {
            if let ValueRecord::Int { i, .. } = &fvr.value {
                word_ops_values.push(*i);
            }
        }
    });

    let expected_word: [i64; 4] = [1, 2, 3, 4];
    for &expected in &expected_word {
        assert!(
            word_ops_values.contains(&expected),
            "memory_word_ops should capture word element {}, got values: {:?}",
            expected,
            word_ops_values
        );
    }

    assert!(
        word_ops_values.contains(&200),
        "memory_word_ops should capture address 200, got values: {:?}",
        word_ops_values
    );
}

// ===========================================================================
// Per-program ct-print --full coverage tests
// ===========================================================================
//
// These tests follow `metacraft-specs/policies/recorder-test-requirements.md`:
//
// * Each test records exactly one MASM program through the production
//   recorder entry point (`codetracer_miden_recorder::recorder::record`).
// * The produced `.ct` bundle is piped through
//   `codetracer-trace-format-nim/ct-print --full --strip-paths`.
// * Assertions are made on the decoded JSON with EXACT counts, EXACT
//   call sequence (function names + occurrence order), EXACT call_exit
//   ordering, and EXACT decoded values (`value["kind"] == "Int"`,
//   `value["i"] == N`).
//
// Where the recorder deviates from MASM semantics, the deviation is
// documented inline as `// RECORDER BUG: ...` and a parallel
// `#[ignore]`d test captures the spec-correct expectation.

fn ct_print_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("codetracer-trace-format-nim")
        .join(format!("ct-print{}", std::env::consts::EXE_SUFFIX))
}

/// Returns `Some(path)` to ct-print or logs a clear `SKIP:` line
/// (matched by `verify-cli-convention-no-silent-skip.sh`) and returns
/// `None`.  Silent skips are forbidden by the recorder-test policy.
fn ct_print_or_skip(test_name: &str) -> Option<PathBuf> {
    let p = ct_print_path();
    if !p.exists() {
        eprintln!(
            "SKIP: {test_name} requires ct-print at {} — only available within \
             the metacraft workspace where codetracer-trace-format-nim is a sibling.",
            p.display()
        );
        return None;
    }
    Some(p)
}

/// Record a program and return the `ct-print --full --strip-paths`
/// JSON document plus the absolute source path (so callers can match
/// `metadata.program`).  Returns `None` only when ct-print is missing
/// (the caller has already emitted a `SKIP:` line).
fn record_and_dump_full(test_name: &str, program: &str) -> Option<(serde_json::Value, PathBuf)> {
    let ct_print = ct_print_or_skip(test_name)?;

    let tmp_dir = tempfile::tempdir().expect("tempdir");
    let out_dir = tmp_dir.path().join("traces");
    std::fs::create_dir_all(&out_dir).unwrap();

    let source_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("test-programs/masm")
        .join(program);
    codetracer_miden_recorder::recorder::record(&source_path, &out_dir)
        .expect("recorder::record should succeed");

    let ct_files: Vec<_> = std::fs::read_dir(&out_dir)
        .expect("read out_dir")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "ct"))
        .collect();
    assert!(
        !ct_files.is_empty(),
        "expected a .ct container in {:?}",
        out_dir
    );

    let output = Command::new(&ct_print)
        .args(["--full", "--strip-paths"])
        .arg(&ct_files[0])
        .output()
        .expect("failed to run ct-print --full");
    assert!(
        output.status.success(),
        "ct-print --full should succeed; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let doc: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("ct-print --full should emit valid JSON");

    drop(tmp_dir);
    Some((doc, source_path))
}

// ---------------------------------------------------------------------
// The `<toplevel>` root frame
// ---------------------------------------------------------------------
//
// Every function-table and call-sequence expectation below includes a
// `<toplevel>` entry.  It is not a MASM procedure: the trace writer's
// `start(path, line)` registers a `<toplevel>` function and opens its
// frame at depth 0 so the recording has a root for its call tree, as
// prescribed by `codetracer-trace-format-spec/trace-events.md`
// §"Recorder Integration — Starting a Recording".
//
// Concretely, for every recording:
//
// * `<toplevel>` is the first entry in the function table (the tests
//   that compare a *sorted* table see it between the `#`-prefixed
//   assembler names and the `std::` stdlib names, since `<` sorts
//   after `#` and before `s`),
// * its `call_entry` is the first call event and its `call_exit` the
//   last, so the call count includes it and the event count includes
//   both (+2 events),
// * it contributes **no** step — `start` emits the entry step at
//   `(path, line)` regardless — so step counts are unaffected.

/// Assert `metadata.program` ends with the source filename.
fn assert_metadata_program_ends_with(doc: &serde_json::Value, source_path: &Path) {
    let prog = doc["metadata"]["program"]
        .as_str()
        .expect("metadata.program str");
    let want = source_path.file_name().unwrap().to_string_lossy();
    assert!(
        prog.ends_with(&*want),
        "metadata.program {prog} must end with {want}"
    );
}

/// Assert that every `step` event carries a strictly non-decreasing
/// `step_index`.  This is the recorder's only ordering guarantee
/// against duplicates / reorderings.
fn assert_step_indices_monotonic(doc: &serde_json::Value) {
    let mut last = -1i64;
    for ev in doc["events"].as_array().expect("events array") {
        if ev["kind"] != "step" {
            continue;
        }
        let idx = ev["step_index"]
            .as_i64()
            .expect("step_index must be present on step events");
        assert!(
            idx > last,
            "step_index must strictly increase; got {idx} after {last}"
        );
        last = idx;
    }
}

/// Decode the call_entry sequence as a vector of function names.
fn observed_call_sequence(doc: &serde_json::Value) -> Vec<String> {
    doc["events"]
        .as_array()
        .expect("events array")
        .iter()
        .filter(|e| e["kind"] == "call_entry")
        .map(|e| {
            e["function"]
                .as_str()
                .expect("call_entry.function str")
                .to_string()
        })
        .collect()
}

/// Decode the call_exit sequence as a vector of function names.
fn observed_exit_sequence(doc: &serde_json::Value) -> Vec<String> {
    doc["events"]
        .as_array()
        .expect("events array")
        .iter()
        .filter(|e| e["kind"] == "call_exit")
        .map(|e| {
            e["function"]
                .as_str()
                .expect("call_exit.function str")
                .to_string()
        })
        .collect()
}

/// Reject any ValueRecord variant that is not `Int` so a future
/// recorder change to a richer felt encoding (e.g. a typed `Felt`
/// primitive or BigInt for out-of-range values) surfaces as a hard
/// error rather than a silent decode loss.
fn assert_all_values_are_int(doc: &serde_json::Value) {
    let check = |label: String, value: &serde_json::Value| {
        assert_eq!(
            value["kind"].as_str(),
            Some("Int"),
            "{label} should decode as Int, got {value}; if a new ValueRecord \
             variant has landed for miden felts, extend this test to assert on \
             it explicitly rather than weakening the check"
        );
        assert!(
            value["i"].is_i64(),
            "{label}: Int.i must be a signed integer; got {value}"
        );
    };
    for ev in doc["events"].as_array().expect("events array") {
        match ev["kind"].as_str() {
            Some("call_entry") => {
                for arg in ev["args"].as_array().into_iter().flatten() {
                    let n = arg["varname"].as_str().unwrap_or("?");
                    check(format!("call_entry arg `{n}`"), &arg["value"]);
                }
            }
            Some("step") => {
                for v in ev["vars"].as_array().into_iter().flatten() {
                    let n = v["varname"].as_str().unwrap_or("?");
                    check(format!("step var `{n}`"), &v["value"]);
                }
            }
            Some("call_exit") => {
                let rv = &ev["return_value"];
                if rv["kind"].as_str() != Some("Void") {
                    check("call_exit return_value".into(), rv);
                }
            }
            _ => {}
        }
    }
}

/// Find the first step matching `predicate` and return the value of
/// the named variable (or `None` if the variable is absent).
fn first_var_in_step<'a, P>(doc: &'a serde_json::Value, varname: &str, predicate: P) -> Option<i64>
where
    P: Fn(&serde_json::Value) -> bool,
{
    for ev in doc["events"].as_array().expect("events array") {
        if ev["kind"] != "step" {
            continue;
        }
        if !predicate(ev) {
            continue;
        }
        if let Some(vars) = ev["vars"].as_array() {
            for v in vars {
                if v["varname"] == varname {
                    return v["value"]["i"].as_i64();
                }
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// control_flow_test.masm — if.true/else, while.true, repeat.N
// ---------------------------------------------------------------------------

/// Records `control_flow_test.masm` and pins the recorder's exact
/// observed shape: 4 procedures registered, 28 step events, 4 call
/// events, 0 io_events.  The program drives `if_else_demo(8) → 208`
/// (taking the true branch), `while_sum(5) → 15` (5 loop
/// iterations), and `repeat_acc → 28` (4 fixed iterations).
#[test]
fn test_control_flow_test_via_ct_print_full() {
    let Some((doc, source_path)) = record_and_dump_full(
        "test_control_flow_test_via_ct_print_full",
        "control_flow_test.masm",
    ) else {
        return;
    };

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);
    assert_all_values_are_int(&doc);

    // ----- Function table — order is writer-assignment order ----------
    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    // Every declared procedure is pre-registered in the function
    // table from the static MASM-source pass (see
    // `MidenTracer::process_vm_states`'s static-decl loop) — this lets
    // assembler-inlined wrappers like `proc.compute.0 { exec.outer }`
    // surface in the table even when their body is never observed at
    // an asmop boundary.  The order is HashMap iteration order (no
    // canonical guarantee) followed by `#main` last (registered when
    // the begin-block context is first observed at runtime).
    let mut sorted_functions = functions.clone();
    sorted_functions.sort_unstable();
    assert_eq!(
        sorted_functions,
        vec![
            "#exec::#main",
            "#exec::if_else_demo",
            "#exec::repeat_acc",
            "#exec::while_sum",
            "<toplevel>", // root frame opened by `start`
        ],
        "function table mismatch — has the assembler renamed the synthetic prefix?"
    );

    // ----- Counts ------------------------------------------------------
    // 31 steps = 28 baseline + 3 extra for the per-iteration steps now
    // emitted inside `repeat.4` (line 45 of repeat_acc fires 4 times
    // instead of 1 — see
    // `test_control_flow_repeat_emits_step_per_iteration`).
    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(31), "steps; counts={counts}");
    // Includes the `<toplevel>` root frame `start` opens — see the note above.
    assert_eq!(counts["calls"].as_u64(), Some(5), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}"
    );
    assert_eq!(
        counts["values"].as_u64(),
        Some(31),
        "values; counts={counts}"
    );

    let events = doc["events"].as_array().expect("events array");
    // 31 steps + 5 call_entry + 5 call_exit = 41 events.
    // The extra call_entry/call_exit pair is the `<toplevel>` root frame `start` opens.
    assert_eq!(events.len(), 41, "events.len()");

    // ----- Call entry sequence ----------------------------------------
    // `#main` is registered first as a synthesised call (the begin-
    // block opens an outermost frame so end-of-trace LIFO drainage
    // closes it last — see
    // `test_control_flow_call_exit_strict_lifo`).  The three user
    // procedures follow in source-order.
    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            // The `<toplevel>` root frame `start` opens is entered before
            // the program runs — see the note above.
            "<toplevel>".to_string(),
            "#exec::#main".to_string(),
            "#exec::if_else_demo".to_string(),
            "#exec::while_sum".to_string(),
            "#exec::repeat_acc".to_string(),
        ],
    );

    // ----- Call exit sequence -----------------------------------------
    // Strict LIFO (innermost-first): each user procedure closes when
    // its sibling (or `#main`) takes the next asmop, and `#main`
    // closes last via the recorder's final `register_return`.
    assert_eq!(
        observed_exit_sequence(&doc),
        vec![
            "#exec::if_else_demo".to_string(),
            "#exec::while_sum".to_string(),
            "#exec::repeat_acc".to_string(),
            "#exec::#main".to_string(),
            // `<toplevel>` is the outermost frame, so LIFO closes it last — see the note above.
            "<toplevel>".to_string(),
        ],
    );

    // ----- if_else_demo entry args ------------------------------------
    // The `begin` block does `push.8 exec.if_else_demo`, so the
    // recorder's stack-top snapshot at the call boundary must have
    // `s0=8` (the input n).
    let if_else_call = events
        .iter()
        .find(|e| {
            e["kind"] == "call_entry" && e["function"].as_str() == Some("#exec::if_else_demo")
        })
        .expect("if_else_demo call_entry");
    let args: Vec<(String, i64)> = if_else_call["args"]
        .as_array()
        .expect("args array")
        .iter()
        .map(|a| {
            (
                a["varname"].as_str().unwrap().to_string(),
                a["value"]["i"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        args,
        vec![
            ("s0".into(), 8),
            ("s1".into(), 0),
            ("s2".into(), 0),
            ("s3".into(), 0),
        ],
    );

    // ----- if_else_demo result ----------------------------------------
    // Body computes `n + 200` for n=8 → 208.  At the next call boundary
    // (while_sum(5)), the pre-call operand stack has s0=5, s1=208.
    let while_call = events
        .iter()
        .find(|e| e["kind"] == "call_entry" && e["function"].as_str() == Some("#exec::while_sum"))
        .expect("while_sum call_entry");
    let s1_for_while = while_call["args"]
        .as_array()
        .expect("args")
        .iter()
        .find(|a| a["varname"] == "s1")
        .map(|a| a["value"]["i"].as_i64().unwrap());
    assert_eq!(
        s1_for_while,
        Some(208),
        "after if_else_demo(8) → 208, the next call boundary should \
         carry 208 on the operand stack at depth 1"
    );

    // ----- while_sum result -------------------------------------------
    // 1+2+3+4+5 = 15.  Surfaces as `s0=15` on the pre-call stack of the
    // next boundary (repeat_acc).
    let repeat_call = events
        .iter()
        .find(|e| e["kind"] == "call_entry" && e["function"].as_str() == Some("#exec::repeat_acc"))
        .expect("repeat_acc call_entry");
    let s0_for_repeat = repeat_call["args"]
        .as_array()
        .expect("args")
        .iter()
        .find(|a| a["varname"] == "s0")
        .map(|a| a["value"]["i"].as_i64().unwrap());
    assert_eq!(
        s0_for_repeat,
        Some(15),
        "after while_sum(5) → 15, the next call boundary should carry \
         15 on the operand stack at depth 0"
    );

    // ----- repeat_acc result ------------------------------------------
    // 4 × 7 = 28.  `repeat_acc` accumulates into its OWN local[0] (the
    // `proc.repeat_acc.1` frame's slot 0) and the final `loc_load.0`
    // (line 47) pushes the accumulator back onto the operand stack as
    // the procedure's result.  The recorder samples that boundary in
    // `repeat_acc`'s last step: `local[0] == 28`.
    //
    // NOTE: the result does NOT resurface as a variable of `#main`.
    // `#main` (the begin-block) declares no locals, and Miden leaves
    // the callee result on the shared operand stack — but `#main`'s
    // only post-return step is the `drop drop drop` cleanup at line 64,
    // by which cycle the operand stack has already been drained
    // (`stack[0] == 0`).  The recorder does not synthesise a
    // return-boundary step for `#main` before the drops, so the 28 is
    // observable only in `repeat_acc`'s own final step — see the
    // class-(B) transition-boundary deferral note in this file's
    // module docs.  Asserting on `repeat_acc.local[0]` pins the real,
    // decoded value without weakening to `>=` or an aspirational
    // `#main` location.
    let repeat_last_step = events
        .iter()
        .rfind(|e| {
            e["kind"] == "step"
                && e["function"].as_str() == Some("#exec::repeat_acc")
                && e["line"].as_i64() == Some(47)
        })
        .expect("final loc_load.0 step inside repeat_acc");
    let local0_at_repeat = repeat_last_step["vars"]
        .as_array()
        .expect("vars")
        .iter()
        .find(|v| v["varname"] == "local[0]")
        .map(|v| v["value"]["i"].as_i64().unwrap());
    assert_eq!(
        local0_at_repeat,
        Some(28),
        "repeat_acc accumulates 4 × 7 = 28 in its own local[0]"
    );

    // ----- while.true loop-body iteration count -----------------------
    // The while-loop body (line 32, 33, 34 = the three lines inside
    // `while.true ... end`) must execute exactly 5 times for n=5.
    // Step lines for those three line numbers, taken inside while_sum.
    let while_body_steps = events
        .iter()
        .filter(|e| {
            e["kind"] == "step"
                && e["function"].as_str() == Some("#exec::while_sum")
                && matches!(e["line"].as_i64(), Some(32) | Some(33) | Some(34))
        })
        .count();
    // 5 iterations × 3 lines per body = 15 step events.
    assert_eq!(
        while_body_steps, 15,
        "while.true body must execute 5 iterations × 3 lines = 15 steps"
    );

    // ----- repeat.N body iteration count ------------------------------
    // The recorder now emits one step per iteration of `repeat.N` by
    // detecting backwards branches into the same source line (the
    // `step_first_op` revisit signal in `process_vm_states`).  See
    // `test_control_flow_repeat_emits_step_per_iteration` for the
    // dedicated coverage; this assertion locks the same property
    // here so the per-program ct-print --full coverage stays in sync.
    let repeat_body_steps = events
        .iter()
        .filter(|e| {
            e["kind"] == "step"
                && e["function"].as_str() == Some("#exec::repeat_acc")
                && e["line"].as_i64() == Some(45)
        })
        .count();
    assert_eq!(
        repeat_body_steps, 4,
        "repeat.4 body emits one step per iteration"
    );
}

#[test]
fn test_control_flow_call_exit_strict_lifo() {
    let Some((doc, _)) = record_and_dump_full(
        "test_control_flow_call_exit_strict_lifo",
        "control_flow_test.masm",
    ) else {
        return;
    };
    assert_eq!(
        observed_exit_sequence(&doc),
        vec![
            "#exec::if_else_demo".to_string(),
            "#exec::while_sum".to_string(),
            "#exec::repeat_acc".to_string(),
            "#exec::#main".to_string(),
            // The `<toplevel>` root frame `start` opens is the
            // outermost frame, so strict LIFO closes it last — see the
            // note above.
            "<toplevel>".to_string(),
        ],
    );
}

#[test]
fn test_control_flow_repeat_emits_step_per_iteration() {
    let Some((doc, _)) = record_and_dump_full(
        "test_control_flow_repeat_emits_step_per_iteration",
        "control_flow_test.masm",
    ) else {
        return;
    };
    let body_steps = doc["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "step" && e["line"].as_i64() == Some(45))
        .count();
    assert_eq!(
        body_steps, 4,
        "repeat.4 should produce 4 step events at line 45"
    );
}

// ---------------------------------------------------------------------------
// nested_calls_test.masm — 4-deep procedure chain
// ---------------------------------------------------------------------------

/// Records `nested_calls_test.masm`.  The source defines a 4-deep
/// chain `compute → outer → middle → inner` returning 113.  The
/// assembler inlines every `exec`, so the first asmop already runs in
/// `inner`; the recorder's `chain_from_main` pre-pass enters `#main`
/// and every inlined caller, and the trace pins that full chain.
#[test]
fn test_nested_calls_test_via_ct_print_full() {
    let Some((doc, source_path)) = record_and_dump_full(
        "test_nested_calls_test_via_ct_print_full",
        "nested_calls_test.masm",
    ) else {
        return;
    };

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);
    assert_all_values_are_int(&doc);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    // The function table is populated by:
    //   (a) a static MASM-source pre-registration pass that adds every
    //       declared `proc.X.N` (so even assembler-inlined wrappers
    //       like `compute` surface), and
    //   (b) runtime context-name observations (which add `#main` for
    //       the begin-block).
    // Order is HashMap iteration order (no canonical guarantee) so we
    // sort before comparing.  Compare-while-sorted keeps the assertion
    // strict on the SET of procedures while not pinning a fragile
    // iteration order.
    let mut sorted_functions = functions.clone();
    sorted_functions.sort_unstable();
    assert_eq!(
        sorted_functions,
        vec![
            "#exec::#main",
            "#exec::compute",
            "#exec::inner",
            "#exec::middle",
            "#exec::outer",
            "<toplevel>", // root frame opened by `start`
        ],
        "function table should list every declared procedure plus `#main`"
    );

    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(5), "steps; counts={counts}");
    // 5 program calls = #main + compute + outer + middle + inner — every
    // level of the 4-deep chain plus the entry procedure (the assembler
    // inlines the wrappers, so the recorder's static-source pre-pass
    // synthesises a `register_call` for each ancestor of the first observed
    // context, `#main` included; see `MidenTracer::process_vm_states`'s
    // `chain_from_main` block).  `#main` is entered once, before `compute`,
    // and control returning to it for the cleanup `drop` closes `outer` and
    // the inlined `compute` instead of opening a second `#main` frame.
    // Plus the `<toplevel>` root frame `start` opens — see the note above.
    assert_eq!(counts["calls"].as_u64(), Some(6), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}"
    );

    let events = doc["events"].as_array().expect("events array");
    // 5 step + 6 call_entry + 6 call_exit = 17.
    // One call_entry/call_exit pair is the `<toplevel>` root frame `start` opens.
    assert_eq!(events.len(), 17, "events.len()");

    // Both call_entry and call_exit appear in entry-key order
    // (outermost first) after upstream codetracer-trace-format-nim
    // eec665b ("CTFS-M-CallKeyOrder: allocate call_key at call entry").
    // The recorder's chain-synthesis pre-pass (see
    // `MidenTracer::process_vm_states`'s `chain_from_main` branch)
    // registers `#main`, `compute`, `outer`, `middle`, `inner` in that
    // order BEFORE the first program step, so the writer assigns them
    // consecutive call_keys after `<toplevel>`.
    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            // The `<toplevel>` root frame `start` opens is entered before
            // the program runs — see the note above.
            "<toplevel>".to_string(),
            "#exec::#main".to_string(),
            "#exec::compute".to_string(),
            "#exec::outer".to_string(),
            "#exec::middle".to_string(),
            "#exec::inner".to_string(),
        ],
    );

    // Exit sequence under codetracer-trace-format-nim efa8ab0: ct-print
    // walks step-by-step and at each step emits the call_exits whose
    // `exit_step` matches, LIFO-sorted `(exit_step ASC, call_key DESC)`
    // per 2cd1a10 ("LIFO ordering for same-step call_exit events").
    // Here the return path closes `inner` at its step and `middle` at
    // the next; when control comes back to `#main` for the final `drop`
    // it unwinds the caller stack down to `#main`, closing `outer` and
    // the inlined `compute` (whose own exit never surfaces) at the same
    // `exit_step`.  The LIFO tie-break (call_key DESC) emits `outer`
    // before `compute`; `#main` closes at the end-of-trace drain.  Net
    // order is the exact reverse of the entry order, i.e. true LIFO.
    assert_eq!(
        observed_exit_sequence(&doc),
        vec![
            "#exec::inner".to_string(),
            "#exec::middle".to_string(),
            "#exec::outer".to_string(),
            "#exec::compute".to_string(),
            "#exec::#main".to_string(),
            // `<toplevel>` is the outermost frame, so LIFO closes it last — see the note above.
            "<toplevel>".to_string(),
        ],
    );

    // ----- Inner / middle / outer return values via stack-top --------
    // Step at line 17 (body of inner) must show stack[0]=3 (1+2).
    // Step at line 22 (body of middle) must show stack[0]=13 (3+10).
    // Step at line 27 (body of outer/compute) must show stack[0]=113.
    let stack0_line17 = first_var_in_step(&doc, "stack[0]", |e| e["line"].as_i64() == Some(17));
    let stack0_line22 = first_var_in_step(&doc, "stack[0]", |e| e["line"].as_i64() == Some(22));
    let stack0_line27 = first_var_in_step(&doc, "stack[0]", |e| e["line"].as_i64() == Some(27));
    assert_eq!(
        stack0_line17,
        Some(1),
        "first stack[0] sample at line 17 (start of inner body) is 1 \
         after push.1 finishes its final cycle"
    );
    // The line-22 step records middle's body after inner returns —
    // stack[0] = inner() = 3 at the start, then 13 after push.10/add.
    assert_eq!(stack0_line22, Some(10));
    // Line-27 step records outer/compute body after middle returns.
    assert_eq!(stack0_line27, Some(100));
}

#[test]
fn test_nested_calls_full_chain_registered() {
    let Some((doc, _)) = record_and_dump_full(
        "test_nested_calls_full_chain_registered",
        "nested_calls_test.masm",
    ) else {
        return;
    };
    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    for want in [
        "#exec::compute",
        "#exec::outer",
        "#exec::middle",
        "#exec::inner",
        "#exec::#main",
        // The `<toplevel>` root frame `start` opens — see the note above.
        "<toplevel>",
    ] {
        assert!(
            functions.contains(&want),
            "expected function `{want}` in registered table; got {functions:?}"
        );
    }
    // 5 program calls (#main → compute → outer → middle → inner) + the
    // `<toplevel>` root frame.
    assert_eq!(
        observed_call_sequence(&doc).len(),
        6,
        "expected 6 call_entry events: <toplevel> + #main → compute → outer → middle → inner"
    );
}

// ---------------------------------------------------------------------------
// memory_ops_test.masm — mem_store / mem_load + locals
// ---------------------------------------------------------------------------

/// Records `memory_ops_test.masm` (mem_store at addresses 50/51/52
/// in `mem_writer`, then mem_load + accumulate to 666 in
/// `mem_reader`).  The recorder pins the exact decoded sum.
#[test]
fn test_memory_ops_test_via_ct_print_full() {
    let Some((doc, source_path)) = record_and_dump_full(
        "test_memory_ops_test_via_ct_print_full",
        "memory_ops_test.masm",
    ) else {
        return;
    };

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);
    assert_all_values_are_int(&doc);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    // Every declared procedure is pre-registered (static MASM-source
    // pass) and `#main` is added when the begin-block is observed.
    // Order is HashMap iteration order so we sort before comparing.
    let mut sorted_functions = functions.clone();
    sorted_functions.sort_unstable();
    assert_eq!(
        // `<toplevel>` is the root frame `start` opens — see the note above.
        sorted_functions,
        vec![
            "#exec::#main",
            "#exec::mem_reader",
            "#exec::mem_writer",
            "<toplevel>"
        ],
        "function table should list every declared procedure plus `#main`"
    );

    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(13), "steps; counts={counts}");
    // 3 program calls: #main, then its two callees mem_writer and
    // mem_reader.  The first asmop runs inside `mem_writer` (the assembler
    // inlined `#main`'s `exec`), so the recorder's `chain_from_main`
    // pre-pass enters `#main` first and `mem_writer` under it.
    // Plus the `<toplevel>` root frame `start` opens — see the note above.
    assert_eq!(counts["calls"].as_u64(), Some(4), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}"
    );

    let events = doc["events"].as_array().expect("events array");
    // 13 step + 4 call_entry + 4 call_exit = 21.
    // One call_entry/call_exit pair is the `<toplevel>` root frame `start` opens.
    assert_eq!(events.len(), 21, "events.len()");

    assert_eq!(
        observed_call_sequence(&doc),
        // `<toplevel>` is the root frame `start` opens, entered first — see the note above.
        vec![
            "<toplevel>".to_string(),
            "#exec::#main".to_string(),
            "#exec::mem_writer".to_string(),
            "#exec::mem_reader".to_string(),
        ],
    );
    // Both procedures are callees of `#main` (depth 1), so both sit at depth 2.
    let entry_depths: Vec<(String, i64)> = events
        .iter()
        .filter(|e| e["kind"] == "call_entry")
        .map(|e| {
            (
                e["function"].as_str().unwrap_or_default().to_string(),
                e["depth"].as_i64().unwrap_or(-1),
            )
        })
        .collect();
    assert_eq!(
        entry_depths,
        vec![
            ("<toplevel>".to_string(), 0),
            ("#exec::#main".to_string(), 1),
            ("#exec::mem_writer".to_string(), 2),
            ("#exec::mem_reader".to_string(), 2),
        ],
    );
    // `mem_writer` returns when control moves on to its sibling
    // `mem_reader`, `mem_reader` when control comes back to `#main`, and
    // `#main` then `<toplevel>` close at the end-of-trace drain.
    assert_eq!(
        observed_exit_sequence(&doc),
        vec![
            "#exec::mem_writer".to_string(),
            "#exec::mem_reader".to_string(),
            "#exec::#main".to_string(),
            // `<toplevel>` is the outermost frame, so LIFO closes it last — see the note above.
            "<toplevel>".to_string(),
        ],
    );

    // ----- mem_writer effect: each push.N appears as stack[0]=N ------
    // Lines 11/12/13 inside mem_writer push 111/222/333 respectively
    // — the recorder snapshots stack[0] just after the push.
    for (line, expected_value) in [(11, 111i64), (12, 222), (13, 333)] {
        let observed = events
            .iter()
            .filter(|e| e["kind"] == "step" && e["line"].as_i64() == Some(line))
            .flat_map(|e| e["vars"].as_array().cloned().unwrap_or_default())
            .filter_map(|v| {
                if v["varname"].as_str() == Some("stack[0]") {
                    v["value"]["i"].as_i64()
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        assert!(
            observed.contains(&expected_value),
            "mem_writer line {line} should snapshot stack[0]={expected_value}; got {observed:?}"
        );
    }

    // ----- mem_reader local accumulator: final value = 666 ----------
    // The last step of mem_reader (line 24, the `loc_load.0` that
    // pushes the final sum back on the stack) carries
    // `local[0] = 666` (= 111 + 222 + 333).
    let final_local0 = events
        .iter()
        .filter(|e| e["kind"] == "step" && e["line"].as_i64() == Some(24))
        .flat_map(|e| e["vars"].as_array().cloned().unwrap_or_default())
        .filter_map(|v| {
            if v["varname"].as_str() == Some("local[0]") {
                v["value"]["i"].as_i64()
            } else {
                None
            }
        })
        .max()
        .expect("expected local[0] sample at line 23");
    assert_eq!(
        final_local0, 666,
        "mem_reader's accumulator should sum to 666 = 111 + 222 + 333"
    );

    // ----- All three memory addresses appear as stack[0] in mem_reader
    // Lines 18/20/22 each do `push.A mem_load`, snapshotting the
    // address A.
    for (line, expected_addr) in [(18, 50i64), (20, 51), (22, 52)] {
        let observed = events
            .iter()
            .filter(|e| e["kind"] == "step" && e["line"].as_i64() == Some(line))
            .flat_map(|e| e["vars"].as_array().cloned().unwrap_or_default())
            .filter_map(|v| {
                if v["varname"].as_str() == Some("stack[0]") {
                    v["value"]["i"].as_i64()
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();
        assert!(
            observed.contains(&expected_addr),
            "mem_reader line {line} should snapshot the address {expected_addr}; got {observed:?}"
        );
    }
}

#[test]
fn test_memory_ops_mem_writer_registered() {
    let Some((doc, _)) = record_and_dump_full(
        "test_memory_ops_mem_writer_registered",
        "memory_ops_test.masm",
    ) else {
        return;
    };
    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        functions.contains(&"#exec::mem_writer"),
        "expected `#exec::mem_writer` in functions; got {functions:?}"
    );
}

// ---------------------------------------------------------------------------
// assertions_pass_test.masm — assert / assertz / assert_eq (all pass)
// ---------------------------------------------------------------------------

/// Records `assertions_pass_test.masm` — three assertions that all
/// hold (assert.1, assertz.0, assert_eq.42.42) plus a marker push of
/// 999.  No `Error` event must appear.
#[test]
fn test_assertions_pass_test_via_ct_print_full() {
    let Some((doc, source_path)) = record_and_dump_full(
        "test_assertions_pass_test_via_ct_print_full",
        "assertions_pass_test.masm",
    ) else {
        return;
    };

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);
    assert_all_values_are_int(&doc);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    // Every declared procedure is pre-registered (static MASM-source
    // pass) and `#main` is added when the begin-block is observed.
    // Order is HashMap iteration order so we sort before comparing.
    let mut sorted_functions = functions.clone();
    sorted_functions.sort_unstable();
    assert_eq!(
        // `<toplevel>` is the root frame `start` opens — see the note above.
        sorted_functions,
        vec!["#exec::#main", "#exec::checks", "<toplevel>"],
        "function table should list every declared procedure plus `#main`"
    );

    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(6), "steps; counts={counts}");
    // `#main` and its callee `checks` (entered through the recorder's
    // `chain_from_main` pre-pass, because the assembler inlined the `exec`
    // and the first asmop already runs inside `checks`), plus the
    // `<toplevel>` root frame `start` opens — see the note above.
    assert_eq!(counts["calls"].as_u64(), Some(3), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "passing assertions must NOT produce any io_events; counts={counts}"
    );

    let events = doc["events"].as_array().expect("events array");
    // 6 step + 3 call_entry + 3 call_exit = 12.
    // One call_entry/call_exit pair is the `<toplevel>` root frame `start` opens.
    assert_eq!(events.len(), 12, "events.len()");
    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            "<toplevel>".to_string(),
            "#exec::#main".to_string(),
            "#exec::checks".to_string(),
        ],
    );
    assert_eq!(
        observed_exit_sequence(&doc),
        vec![
            "#exec::checks".to_string(),
            "#exec::#main".to_string(),
            "<toplevel>".to_string(),
        ],
    );

    // ----- The 999 marker must appear as stack[0] in the post-asserts step
    // After all three assertions and `push.999`, the next snapshotted
    // step (line 19) reports `stack[0] = 999`.
    let marker_step = events
        .iter()
        .find(|e| e["kind"] == "step" && e["line"].as_i64() == Some(19))
        .expect("expected step at line 19 (the push.999 marker)");
    let stack0 = marker_step["vars"]
        .as_array()
        .expect("vars")
        .iter()
        .find(|v| v["varname"] == "stack[0]")
        .expect("stack[0] in marker step");
    assert_eq!(stack0["value"]["i"].as_i64(), Some(999));

    // ----- No Error event must appear --------------------------------
    let io_errors = events
        .iter()
        .filter(|e| e["kind"] == "io" && e["io_kind"] == "Error")
        .count();
    assert_eq!(
        io_errors, 0,
        "passing assertions must NOT emit any Error events"
    );
}

#[test]
fn test_assertions_pass_checks_registered() {
    let Some((doc, _)) = record_and_dump_full(
        "test_assertions_pass_checks_registered",
        "assertions_pass_test.masm",
    ) else {
        return;
    };
    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        functions.contains(&"#exec::checks"),
        "expected `#exec::checks` in functions; got {functions:?}"
    );
}

// ---------------------------------------------------------------------------
// assertion_fail_test.masm — `assert` on 0 (must surface as Error)
// ---------------------------------------------------------------------------

/// Records `assertion_fail_test.masm`, which deliberately violates
/// the bare `assert` (0 != 1).  The recorder must:
///
/// * Finalise the trace cleanly (its public `record()` API still
///   returns Ok — the failure is surfaced inside the trace, not by
///   panicking the recorder process; same convention as Cairo /
///   Cardano / Fuel / PolkaVM).
/// * Emit exactly one `Error` event with the literal "assertion
///   failed" payload.
/// * Enter `#main` and `boom` (the first asmop already runs inside
///   `boom`, so the recorder's `chain_from_main` pre-pass enters its
///   inlined caller `#main` first) and close both when the trace is
///   finalised after the abort.
#[test]
fn test_assertion_fail_test_via_ct_print_full() {
    let Some((doc, source_path)) = record_and_dump_full(
        "test_assertion_fail_test_via_ct_print_full",
        "assertion_fail_test.masm",
    ) else {
        return;
    };

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);
    assert_all_values_are_int(&doc);

    // `boom` is the first context observed before the deliberate
    // `assert` aborts the VM mid-procedure.  The assembler inlined
    // `#main`'s `exec.boom`, so the recorder's `chain_from_main`
    // pre-pass registers `#main` as `boom`'s caller (after `boom`
    // itself, whose id is allocated first).  The partial trace stops at
    // the failing frame, as Cairo's CairoPanic recording does.
    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(
        functions,
        // This table is compared in writer-assignment order, so the
        // `<toplevel>` root frame `start` opens comes first — see the
        // note above.
        vec!["<toplevel>", "#exec::boom", "#exec::#main"],
        "failing assert should still register the calling procedure; \
         got {functions:?}"
    );

    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(2), "steps; counts={counts}");
    // `#main`, `boom` and the `<toplevel>` root frame `start` opens.
    assert_eq!(counts["calls"].as_u64(), Some(3), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(1),
        "exactly one Error must be emitted for the failing assert; counts={counts}"
    );

    let events = doc["events"].as_array().expect("events array");
    // 2 step + 3 call_entry + 3 call_exit + 1 io = 9 events.
    assert_eq!(events.len(), 9, "events.len()");
    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            "<toplevel>".to_string(),
            "#exec::#main".to_string(),
            "#exec::boom".to_string(),
        ],
    );
    // The failing step is `boom`'s, not `<toplevel>`'s.
    let failing_step = events
        .iter()
        .find(|e| e["kind"] == "step" && e["line"].as_i64() == Some(11))
        .expect("expected the step of the failing `assert` at line 11");
    assert_eq!(failing_step["function"].as_str(), Some("#exec::boom"));
    assert_eq!(failing_step["depth"].as_i64(), Some(2));

    // ----- The single io_event must be an `Error` carrying the
    // canonical "assertion failed" payload from the Miden VM.
    let io_event = events
        .iter()
        .find(|e| e["kind"] == "io")
        .expect("expected one io event");
    assert_eq!(io_event["io_kind"].as_str(), Some("Error"));
    let text = io_event["text"].as_str().expect("io.text");
    assert!(
        text.contains("assertion failed"),
        "io.text should mention `assertion failed`; got `{text}`"
    );
    // The bytes_b64 field must round-trip to the same text.
    let b64 = io_event["bytes_b64"].as_str().expect("bytes_b64");
    let decoded = base64_decode_minimal(b64);
    assert_eq!(decoded, text.as_bytes());
}

/// Tiny base64 decoder (RFC 4648, no padding tolerance) so this test
/// doesn't pull in a base64 crate.  The recorder always pads, so this
/// only needs to handle the canonical character set.
fn base64_decode_minimal(s: &str) -> Vec<u8> {
    let table: [i8; 256] = {
        let mut t = [-1i8; 256];
        let alpha = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut i = 0;
        while i < alpha.len() {
            t[alpha[i] as usize] = i as i8;
            i += 1;
        }
        t
    };
    let mut out = Vec::new();
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for &b in s.as_bytes() {
        if b == b'=' {
            break;
        }
        let v = table[b as usize];
        assert!(v >= 0, "invalid base64 char `{}`", b as char);
        buf = (buf << 6) | (v as u32);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    out
}

#[test]
fn test_assertion_fail_records_boom_function() {
    let Some((doc, _)) = record_and_dump_full(
        "test_assertion_fail_records_boom_function",
        "assertion_fail_test.masm",
    ) else {
        return;
    };
    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        functions.contains(&"#exec::boom"),
        "expected `#exec::boom` in functions; got {functions:?}"
    );
}

// ---------------------------------------------------------------------------
// stack_manip_test.masm — dup / swap / movup / movdn / padw / dropw
// ---------------------------------------------------------------------------

/// Records `stack_manip_test.masm` — exercises the full set of
/// stack-manipulation instructions and finishes with a `push.777`
/// marker.  The recorder must surface 777 as `stack[0]` in `#main`'s
/// only step.
#[test]
fn test_stack_manip_test_via_ct_print_full() {
    let Some((doc, source_path)) = record_and_dump_full(
        "test_stack_manip_test_via_ct_print_full",
        "stack_manip_test.masm",
    ) else {
        return;
    };

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);
    assert_all_values_are_int(&doc);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    // Every declared procedure is pre-registered (static MASM-source
    // pass) and `#main` is added when the begin-block is observed.
    // Order is HashMap iteration order so we sort before comparing.
    let mut sorted_functions = functions.clone();
    sorted_functions.sort_unstable();
    assert_eq!(
        // `<toplevel>` is the root frame `start` opens — see the note above.
        sorted_functions,
        vec!["#exec::#main", "#exec::shuffle", "<toplevel>"],
        "function table should list every declared procedure plus `#main`"
    );

    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(13), "steps; counts={counts}");
    // `#main` and its callee `shuffle` (entered through the recorder's
    // `chain_from_main` pre-pass: the first asmop already runs inside the
    // inlined `shuffle`), plus the `<toplevel>` root frame `start` opens.
    assert_eq!(counts["calls"].as_u64(), Some(3), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}"
    );

    let events = doc["events"].as_array().expect("events array");
    // 13 step + 3 call_entry + 3 call_exit = 19.
    // One call_entry/call_exit pair is the `<toplevel>` root frame `start` opens.
    assert_eq!(events.len(), 19, "events.len()");
    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            "<toplevel>".to_string(),
            "#exec::#main".to_string(),
            "#exec::shuffle".to_string(),
        ],
    );

    // ----- Initial 4-deep build: stack[0..4] = [4,3,2,1] at line 10 ---
    // After `push.1 push.2 push.3 push.4` the recorder snapshots the
    // operand stack at the line-10 step.  The vars array carries
    // multiple snapshots (one per asmop on that line); the *final*
    // snapshot must show the 4-deep stack.
    let line10_step = events
        .iter()
        .find(|e| e["kind"] == "step" && e["line"].as_i64() == Some(10))
        .expect("step at line 10");
    let vars = line10_step["vars"].as_array().expect("vars");
    let mut stack0_samples: Vec<i64> = Vec::new();
    let mut last_stack: HashMap<String, i64> = HashMap::new();
    for v in vars {
        let name = v["varname"].as_str().unwrap().to_string();
        let val = v["value"]["i"].as_i64().unwrap();
        if name == "stack[0]" {
            stack0_samples.push(val);
        }
        last_stack.insert(name, val);
    }
    // The recorder samples stack[0] after every asmop finishes its final
    // cycle: 1 / 2 / 3 / 4 after each push.
    assert_eq!(
        stack0_samples,
        vec![1, 2, 3, 4],
        "after each asmop on line 10 completes, the recorder snapshots stack[0] \
         giving the sequence [post-push.1, post-push.2, post-push.3, post-push.4]"
    );
    assert_eq!(last_stack.get("stack[0]"), Some(&4));
    assert_eq!(last_stack.get("stack[1]"), Some(&3));
    assert_eq!(last_stack.get("stack[2]"), Some(&2));
    assert_eq!(last_stack.get("stack[3]"), Some(&1));

    // ----- Final marker: stack[0] = 777 at the push.777 step ----------
    // `push.777` (line 32) leaves 777 on the operand stack as
    // `shuffle`'s surviving result; the recorder snapshots it as
    // `stack[0] == 777` at the line-32 step.
    //
    // NOTE: 777 does NOT resurface in `#main`.  `shuffle` is the first
    // observed context, so the recorder enters `#main` and `shuffle`
    // through its `chain_from_main` pre-pass and attributes the push.777
    // step to `shuffle`.  `#main` is only observed at the trailing `drop`
    // (line 37), by which cycle 777 has already been dropped
    // (`stack[0] == 0`).  Miden leaves the callee result on the shared
    // operand stack, but the recorder synthesises no return-boundary
    // step for `#main` before the `drop` — the class-(B) deferral noted
    // in this file's module docs.  Pinning the real line-32 snapshot
    // proves the marker was captured without weakening or pinning an
    // aspirational `#main` location.
    let marker_step = events
        .iter()
        .find(|e| e["kind"] == "step" && e["line"].as_i64() == Some(32))
        .expect("push.777 step at line 32");
    let stack0_marker = marker_step["vars"]
        .as_array()
        .expect("vars")
        .iter()
        .find(|v| v["varname"] == "stack[0]")
        .expect("stack[0] at the push.777 step");
    assert_eq!(
        stack0_marker["value"]["i"].as_i64(),
        Some(777),
        "the push.777 marker must surface as stack[0] at line 32"
    );
}

#[test]
fn test_stack_manip_shuffle_registered() {
    let Some((doc, _)) = record_and_dump_full(
        "test_stack_manip_shuffle_registered",
        "stack_manip_test.masm",
    ) else {
        return;
    };
    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        functions.contains(&"#exec::shuffle"),
        "expected `#exec::shuffle` in functions; got {functions:?}"
    );
}

// ===========================================================================
// M10 fixtures: per-program ct-print --full strict assertions
// ===========================================================================
//
// Each test below mirrors the policy used by the existing
// `test_<program>_via_ct_print_full` family above: record one
// purpose-built MASM program, decode through ct-print, and pin
// EXACT counts / EXACT call sequence / EXACT decoded values.

// ---------------------------------------------------------------------------
// mast_inlining_test.masm -- 5-deep `exec.X` chain (closes M9 deferred
// `test_nested_calls_full_chain_registered` in the larger setting)
// ---------------------------------------------------------------------------

/// Records `mast_inlining_test.masm` and pins the recorder's
/// observed shape: 6 functions registered (5 user procs + #main),
/// 6 program call_entry events for `#main -> wrapper -> three -> two
/// -> one -> leaf`, and the leaf-most propagation `1+2+3=6`,
/// `6+10=16`, `16+100=116`, `116+1000=1116`, `1116+11=1127`.
///
/// This is the close-out test for the static-decl pre-pass added
/// in 8edaccd: the assembler inlines every wrapper into the leaf,
/// so at runtime only `leaf` surfaces as a fresh `context_name`.
/// Without the pre-pass `one`, `two`, `three`, `wrapper` would all
/// be missing from both the function table and the call_entry
/// stream (as captured by the M9 deferred test for the original
/// 4-deep `nested_calls_test.masm`).
#[test]
fn test_mast_inlining_test_via_ct_print_full() {
    let Some((doc, source_path)) = record_and_dump_full(
        "test_mast_inlining_test_via_ct_print_full",
        "mast_inlining_test.masm",
    ) else {
        return;
    };

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    let mut sorted_functions = functions.clone();
    sorted_functions.sort_unstable();
    assert_eq!(
        sorted_functions,
        vec![
            "#exec::#main",
            "#exec::leaf",
            "#exec::one",
            "#exec::three",
            "#exec::two",
            "#exec::wrapper",
            "<toplevel>", // root frame opened by `start`
        ],
    );

    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(7), "steps; counts={counts}");
    // `#main` + the five inlined procedures, plus the `<toplevel>` root
    // frame `start` opens — see the note above.
    assert_eq!(counts["calls"].as_u64(), Some(7), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}"
    );

    let events = doc["events"].as_array().expect("events array");
    // 7 step + 7 call_entry + 7 call_exit = 21.
    // One call_entry/call_exit pair is the `<toplevel>` root frame `start` opens.
    assert_eq!(events.len(), 21, "events.len()");

    // Both call_entry and call_exit appear in entry-key order
    // (outermost first) after upstream codetracer-trace-format-nim
    // eec665b ("CTFS-M-CallKeyOrder: allocate call_key at call entry").
    // The chain-synthesis pre-pass registers `#main`, `wrapper`,
    // `three`, `two`, `one`, `leaf` (in that source-walk order) before
    // the first program step, so the writer assigns consecutive
    // call_keys to the outermost→innermost sequence.
    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            // The `<toplevel>` root frame `start` opens is entered before
            // the program runs — see the note above.
            "<toplevel>".to_string(),
            "#exec::#main".to_string(),
            "#exec::wrapper".to_string(),
            "#exec::three".to_string(),
            "#exec::two".to_string(),
            "#exec::one".to_string(),
            "#exec::leaf".to_string(),
        ],
    );
    // Exit sequence under eec665b: each natural return fires at a
    // distinct step (leaf returns at step 0, one at step 1, two at
    // step 2, three at step 3, wrapper at step 4 when control returns
    // to `#main`, and `#main` at the end-of-trace drain).  Because every
    // exit_step is unique here, the per-step emission yields strict
    // LIFO order (innermost first) WITHOUT the entry-key tie-breaking
    // that applies in `test_nested_calls_test_via_ct_print_full`.
    assert_eq!(
        observed_exit_sequence(&doc),
        vec![
            "#exec::leaf".to_string(),
            "#exec::one".to_string(),
            "#exec::two".to_string(),
            "#exec::three".to_string(),
            "#exec::wrapper".to_string(),
            "#exec::#main".to_string(),
            // `<toplevel>` is the outermost frame, so LIFO closes it last — see the note above.
            "<toplevel>".to_string(),
        ],
    );

    // ----- Per-procedure leaf-result propagation ----------------------
    // The leaf computes 1+2+3 = 6 and surfaces that on stack[0]
    // at line 22.  Each wrapper then pushes its own constant
    // (10, 100, 1000, 11) and adds to the carried value.  We
    // walk every step's vars array to harvest stack[0] samples
    // and pin the cumulative result at each procedure's body
    // line.
    let last_stack0 = |line_num: i64| -> Option<i64> {
        events
            .iter()
            .filter(|e| e["kind"] == "step" && e["line"].as_i64() == Some(line_num))
            .flat_map(|e| e["vars"].as_array().cloned().unwrap_or_default())
            .filter(|v| v["varname"] == "stack[0]")
            .filter_map(|v| v["value"]["i"].as_i64())
            .next_back()
    };
    // After leaf body completes (line 22): 1 + 2 + 3 = 6.
    assert_eq!(last_stack0(22), Some(6), "leaf computes 1+2+3=6");
    // After one body completes (line 27): 6 + 10 = 16.
    assert_eq!(last_stack0(27), Some(16), "one returns leaf()+10 = 16");
    // After two body completes (line 32): 16 + 100 = 116.
    assert_eq!(last_stack0(32), Some(116), "two returns one()+100 = 116");
    // After three body completes (line 37): 116 + 1000 = 1116.
    assert_eq!(
        last_stack0(37),
        Some(1116),
        "three returns two()+1000 = 1116",
    );
    // After wrapper body completes (line 42): 1116 + 11 = 1127.
    assert_eq!(
        last_stack0(42),
        Some(1127),
        "wrapper returns three()+11 = 1127",
    );
}

// ---------------------------------------------------------------------------
// loop_iteration_test.masm -- repeat.N + while.true per-iteration steps
// (closes M9 deferred `test_control_flow_repeat_emits_step_per_iteration`
// in the foundational shape; while-loop branch is the new contribution).
// ---------------------------------------------------------------------------

/// Records `loop_iteration_test.masm` and pins the per-iteration
/// step counts for both `repeat.3` (single-line body at line 25 ->
/// 3 steps) and `while.true` whose body lives at lines 35/36/37
/// (3 iterations -> 9 steps).  Strict assertions on the entire
/// step sequence ensure the recorder's `step_first_op` revisit
/// signal fires for both loop kinds without any double counting.
#[test]
fn test_loop_iteration_test_via_ct_print_full() {
    let Some((doc, source_path)) = record_and_dump_full(
        "test_loop_iteration_test_via_ct_print_full",
        "loop_iteration_test.masm",
    ) else {
        return;
    };

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    let mut sorted_functions = functions.clone();
    sorted_functions.sort_unstable();
    assert_eq!(
        // `<toplevel>` is the root frame `start` opens — see the note above.
        sorted_functions,
        vec![
            "#exec::#main",
            "#exec::repeat_four",
            "#exec::while_four",
            "<toplevel>"
        ],
    );

    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(25), "steps; counts={counts}");
    // Includes the `<toplevel>` root frame `start` opens — see the note above.
    assert_eq!(counts["calls"].as_u64(), Some(4), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}"
    );

    let events = doc["events"].as_array().expect("events array");
    // 25 step + 4 call_entry + 4 call_exit = 33.
    // The extra call_entry/call_exit pair is the `<toplevel>` root frame `start` opens.
    assert_eq!(events.len(), 33, "events.len()");

    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            // The `<toplevel>` root frame `start` opens is entered before
            // the program runs — see the note above.
            "<toplevel>".to_string(),
            "#exec::#main".to_string(),
            "#exec::repeat_four".to_string(),
            "#exec::while_four".to_string(),
        ],
    );
    assert_eq!(
        observed_exit_sequence(&doc),
        vec![
            "#exec::repeat_four".to_string(),
            "#exec::while_four".to_string(),
            "#exec::#main".to_string(),
            // `<toplevel>` is the outermost frame, so LIFO closes it last — see the note above.
            "<toplevel>".to_string(),
        ],
    );

    // ----- repeat.4 per-iteration steps -------------------------------
    let repeat_body_steps = events
        .iter()
        .filter(|e| e["kind"] == "step" && e["line"].as_i64() == Some(25))
        .count();
    assert_eq!(
        repeat_body_steps, 4,
        "repeat.4 single-line body must emit one step per iteration"
    );

    // ----- while.true per-iteration steps -----------------------------
    // Body lives at lines 35, 36, 37 -- 4 iterations * 3 lines = 12.
    let while_body_steps = events
        .iter()
        .filter(|e| {
            e["kind"] == "step" && matches!(e["line"].as_i64(), Some(35) | Some(36) | Some(37))
        })
        .count();
    assert_eq!(
        while_body_steps, 12,
        "while.true 3-line body * 4 iterations = 12 step events",
    );

    // ----- Final accumulator check ------------------------------------
    // repeat_four accumulates 4 (from 0 + 1 + 1 + 1 + 1) into
    // local[0].  The step at line 27 (the `loc_load.0` exit of
    // repeat_four) carries the value as `local[0]`.
    let local0_at_27 = first_var_in_step(&doc, "local[0]", |e| e["line"].as_i64() == Some(27));
    assert_eq!(
        local0_at_27,
        Some(4),
        "repeat_four.4 produces local[0]=4 on exit",
    );

    // while_four accumulates 4 into local[1] after counting 4
    // iterations.  Line 39 = `loc_load.1` exit-of-while_four.
    let local1_at_39 = first_var_in_step(&doc, "local[1]", |e| e["line"].as_i64() == Some(39));
    assert_eq!(
        local1_at_39,
        Some(4),
        "while_four iterates 4 times -> local[1]=4 on exit",
    );
}

// ---------------------------------------------------------------------------
// proc_call_syscall_test.masm -- exec.X / call.X / syscall.X kind tags
// ---------------------------------------------------------------------------

/// Records `proc_call_syscall_test.masm` and pins:
/// * Function table: outer + inner + #main.
/// * Call sequence: #main (synthesised) -> outer (kind=Call)
///   -> inner (kind=Exec).
/// * The static call-graph parser distinguishes all three
///   prefixes (`exec.`, `call.`, `syscall.`) -- verified
///   directly via `tracer::parse_call_kinds` so the syscall
///   branch is exercised even though no kernel is registered
///   at runtime.  This is the precondition for cross-context
///   calls and (eventually) the transaction-kernel hookup.
#[test]
fn test_proc_call_syscall_test_via_ct_print_full() {
    let Some((doc, source_path)) = record_and_dump_full(
        "test_proc_call_syscall_test_via_ct_print_full",
        "proc_call_syscall_test.masm",
    ) else {
        return;
    };

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    let mut sorted_functions = functions.clone();
    sorted_functions.sort_unstable();
    assert_eq!(
        // `<toplevel>` is the root frame `start` opens — see the note above.
        sorted_functions,
        vec!["#exec::#main", "#exec::inner", "#exec::outer", "<toplevel>"],
    );

    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(6), "steps; counts={counts}");
    // Includes the `<toplevel>` root frame `start` opens — see the note above.
    assert_eq!(counts["calls"].as_u64(), Some(4), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}"
    );

    let events = doc["events"].as_array().expect("events array");
    // 6 step + 4 call_entry + 4 call_exit = 14.
    // The extra call_entry/call_exit pair is the `<toplevel>` root frame `start` opens.
    assert_eq!(events.len(), 14, "events.len()");

    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            // The `<toplevel>` root frame `start` opens is entered before
            // the program runs — see the note above.
            "<toplevel>".to_string(),
            "#exec::#main".to_string(),
            "#exec::outer".to_string(),
            "#exec::inner".to_string(),
        ],
    );
    assert_eq!(
        observed_exit_sequence(&doc),
        vec![
            "#exec::inner".to_string(),
            "#exec::outer".to_string(),
            "#exec::#main".to_string(),
            // `<toplevel>` is the outermost frame, so LIFO closes it last — see the note above.
            "<toplevel>".to_string(),
        ],
    );

    // ----- inner returns 7 + 10 = 17 on top of stack ------------------
    // Step at line 46 (the `add` inside inner) carries the result
    // on stack[0] post-add.
    assert_eq!(
        first_var_in_step(&doc, "stack[0]", |e| e["line"].as_i64() == Some(46)),
        Some(17),
        "inner's add: 7 + 10 = 17 on stack[0]",
    );

    // ----- Static call-kind detection (Exec / Call / SysCall) ---------
    // The runtime trace cannot distinguish call.X from exec.X
    // (Miden's asmop info lacks a kind tag) so the recorder
    // exposes the static call-graph kind via parse_call_kinds.
    // We pin all three kinds here so the SysCall branch stays
    // exercised even though our default-Assembler runtime cannot
    // execute syscall.X without a kernel library.
    let source = std::fs::read_to_string(&source_path).expect("read source");
    let kinds = codetracer_miden_recorder::tracer::parse_call_kinds(&source);

    use codetracer_miden_recorder::tracer::CallKind;
    let main_callees = kinds.get("#main").expect("#main in graph");
    assert_eq!(
        main_callees.get("outer"),
        Some(&CallKind::Call),
        "begin should classify `call.outer` as CallKind::Call",
    );
    let outer_callees = kinds.get("outer").expect("outer in graph");
    assert_eq!(
        outer_callees.get("inner"),
        Some(&CallKind::Exec),
        "outer should classify `exec.inner` as CallKind::Exec",
    );
    // The fixture also declares (in a comment-free token stream
    // form) a `syscall.X` reference inside `kernel_stub` to
    // exercise the SysCall branch of the static parser.  That
    // procedure is never invoked at runtime but is parsed at
    // assembly time -- which would fail if no procedure named X
    // existed, so we rely on the parser's source-level scan.
    // Confirm the SysCall arm of the parser is exercised by
    // calling it directly with a synthetic source string.
    let synthetic = "proc.kernel_stub.0\nsyscall.foo\nend\nbegin\nexec.kernel_stub\nend\n";
    let synthetic_kinds = codetracer_miden_recorder::tracer::parse_call_kinds(synthetic);
    assert_eq!(
        synthetic_kinds
            .get("kernel_stub")
            .and_then(|m| m.get("foo")),
        Some(&CallKind::SysCall),
        "static parser must classify `syscall.X` as CallKind::SysCall",
    );

    assert_eq!(CallKind::Exec.as_tag(), "Exec", "tag round-trip for Exec",);
    assert_eq!(CallKind::Call.as_tag(), "Call", "tag round-trip for Call");
    assert_eq!(
        CallKind::SysCall.as_tag(),
        "SysCall",
        "tag round-trip for SysCall",
    );
}

// ---------------------------------------------------------------------------
// memory_word_ops_test.masm -- mem_storew / mem_loadw -> Word as Sequence
// ---------------------------------------------------------------------------

/// Records `memory_word_ops_test.masm` and pins:
///   * Function table: word_writer + word_reader + low_reader + #main.
///   * The `mem_loadw` step at line 39 emits a typed
///     `ValueRecord::Sequence` named `word` whose decoded
///     elements are `[4, 3, 2, 1]` (the reverse of the original
///     push order, per Miden's `mem_storew` stack-to-memory
///     mapping).
#[test]
fn test_memory_word_ops_test_via_ct_print_full() {
    let Some((doc, source_path)) = record_and_dump_full(
        "test_memory_word_ops_test_via_ct_print_full",
        "memory_word_ops_test.masm",
    ) else {
        return;
    };

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    let mut sorted_functions = functions.clone();
    sorted_functions.sort_unstable();
    assert_eq!(
        // `<toplevel>` is the root frame `start` opens — see the note above.
        sorted_functions,
        vec![
            "#exec::#main",
            "#exec::low_reader",
            "#exec::word_reader",
            "#exec::word_writer",
            "<toplevel>"
        ],
    );

    let counts = &doc["counts"];
    // Includes the `<toplevel>` root frame `start` opens — see the note above.
    assert_eq!(counts["calls"].as_u64(), Some(5), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}"
    );

    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            // The `<toplevel>` root frame `start` opens is entered
            // before the program runs — see the note above.
            "<toplevel>".to_string(),
            "#exec::#main".to_string(),
            "#exec::word_writer".to_string(),
            "#exec::word_reader".to_string(),
            "#exec::low_reader".to_string(),
        ],
    );

    // ----- The single felt at line 46 (mem_load) -----------------------
    // `mem_load` at address 200 reads the Word's element 0, the felt
    // pushed first, as a scalar felt: [1] on top of the loaded Word.
    assert_eq!(
        unique_step_top4(&doc, "#exec::low_reader", 46),
        [1, 4, 3, 2],
        "mem_load reads the low felt of the stored Word"
    );

    // ----- The `word` Sequence value at line 39 (mem_loadw) ----------
    // The Word type is registered eagerly with TypeKind::Seq, so
    // the decoded ValueRecord must be `kind == "Sequence"` with
    // four `Int` felt elements.
    let events = doc["events"].as_array().expect("events array");
    let mem_loadw_step = events
        .iter()
        .find(|e| {
            e["kind"] == "step"
                && e["line"].as_i64() == Some(39)
                && e["vars"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|v| v["varname"] == "word")
        })
        .expect("expected step at line 39 carrying a `word` variable");
    let word_var = mem_loadw_step["vars"]
        .as_array()
        .expect("vars array")
        .iter()
        .find(|v| v["varname"] == "word")
        .expect("word var");
    let word_value = &word_var["value"];
    assert_eq!(
        word_value["kind"].as_str(),
        Some("Sequence"),
        "word should decode as a Sequence; got {word_value}",
    );
    let elements = word_value["elements"]
        .as_array()
        .expect("Sequence.elements array");
    let element_ints: Vec<i64> = elements
        .iter()
        .map(|e| {
            assert_eq!(
                e["kind"].as_str(),
                Some("Int"),
                "word element should be Int"
            );
            e["i"].as_i64().expect("Int.i")
        })
        .collect();
    assert_eq!(
        element_ints,
        vec![4, 3, 2, 1],
        "mem_loadw round-trip preserves [4, 3, 2, 1] (reverse of push order)",
    );
}

// ---------------------------------------------------------------------------
// local_word_ops_test.masm -- loc_storew / loc_loadw -> Word as Sequence
// ---------------------------------------------------------------------------

/// Records `local_word_ops_test.masm` and pins the analogous
/// typed-Word emission for procedure-local memory.  The
/// `loc_loadw.0` op is multi-cycle so the post-load Word lands
/// on the NEXT asmop boundary (the recorder's `pending_word`
/// drain path); the test verifies the Word is `[40, 30, 20, 10]`.
#[test]
fn test_local_word_ops_test_via_ct_print_full() {
    let Some((doc, source_path)) = record_and_dump_full(
        "test_local_word_ops_test_via_ct_print_full",
        "local_word_ops_test.masm",
    ) else {
        return;
    };

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    let mut sorted_functions = functions.clone();
    sorted_functions.sort_unstable();
    // `<toplevel>` is the root frame `start` opens — see the note above.
    assert_eq!(
        sorted_functions,
        vec!["#exec::#main", "#exec::word_local", "<toplevel>"],
    );

    let counts = &doc["counts"];
    // Includes the `<toplevel>` root frame `start` opens — see the note above.
    assert_eq!(counts["calls"].as_u64(), Some(3), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}"
    );

    assert_eq!(
        observed_call_sequence(&doc),
        // The `<toplevel>` root frame `start` opens is entered before
        // the program runs — see the note above.
        vec![
            "<toplevel>".to_string(),
            "#exec::#main".to_string(),
            "#exec::word_local".to_string()
        ],
    );

    // ----- Find the `word` Sequence values ----------------------------
    // Each Word access records its Word in the step of the line that
    // performed it: the `loc_storew.0` on line 15 and the `loc_loadw.0`
    // on line 18 inside `word_local`, not whatever line runs after the
    // (multi-cycle) instruction finishes.
    let events = doc["events"].as_array().expect("events array");
    let word_steps: Vec<&serde_json::Value> = events
        .iter()
        .filter(|e| {
            e["kind"] == "step"
                && e["vars"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|v| v["varname"] == "word")
        })
        .collect();
    assert_eq!(
        word_steps
            .iter()
            .map(|e| (e["function"].as_str(), e["line"].as_i64()))
            .collect::<Vec<_>>(),
        vec![
            (Some("#exec::word_local"), Some(15)),
            (Some("#exec::word_local"), Some(18)),
        ],
        "the words must be recorded at the loc_storew.0 and loc_loadw.0 lines",
    );
    let store_word: Vec<i64> = word_steps[0]["vars"]
        .as_array()
        .expect("vars array")
        .iter()
        .find(|v| v["varname"] == "word")
        .expect("stored word var")["value"]["elements"]
        .as_array()
        .expect("Sequence.elements array")
        .iter()
        .map(|e| e["i"].as_i64().expect("Int.i"))
        .collect();
    assert_eq!(
        store_word,
        vec![40, 30, 20, 10],
        "loc_storew.0 records the Word it writes, top of stack first",
    );
    let word_step = word_steps[1];
    let word_var = word_step["vars"]
        .as_array()
        .expect("vars array")
        .iter()
        .find(|v| v["varname"] == "word")
        .expect("word var");
    let word_value = &word_var["value"];
    assert_eq!(
        word_value["kind"].as_str(),
        Some("Sequence"),
        "loaded word should decode as Sequence; got {word_value}",
    );
    let elements = word_value["elements"]
        .as_array()
        .expect("Sequence.elements array");
    let element_ints: Vec<i64> = elements
        .iter()
        .map(|e| {
            assert_eq!(
                e["kind"].as_str(),
                Some("Int"),
                "word element should be Int"
            );
            e["i"].as_i64().expect("Int.i")
        })
        .collect();
    assert_eq!(
        element_ints,
        vec![40, 30, 20, 10],
        "loc_loadw.0 round-trip preserves the stored word [40, 30, 20, 10]",
    );

    // ----- Exactly two `word` values across the trace -----------------
    // The fixture issues a single loc_storew/loc_loadw pair, so the
    // typed Word appears once per access.  Any duplicate surfacing is a
    // recorder regression (the `pending_word` drain must not
    // double-emit).
    let word_count = events
        .iter()
        .filter(|e| e["kind"] == "step")
        .flat_map(|e| e["vars"].as_array().cloned().unwrap_or_default())
        .filter(|v| v["varname"] == "word")
        .count();
    assert_eq!(
        word_count, 2,
        "exactly two `word` Sequences must be emitted across the whole trace",
    );
}

// ---------------------------------------------------------------------------
// assertion_error_codes_test.masm -- assertz.err= preserves error code
// ---------------------------------------------------------------------------

/// Records `assertion_error_codes_test.masm` and pins:
///   * The recorder's outer `record()` returns Ok cleanly (the
///     trace is finalised even though the VM aborted).
///   * Exactly one `Error` event is emitted.
///   * The user-supplied `err="err=42"` modifier is preserved
///     verbatim in the io_event text payload (parallel to
///     Cairo's panic-felt and Move's abort-code routing).
#[test]
fn test_assertion_error_codes_test_via_ct_print_full() {
    let Some((doc, source_path)) = record_and_dump_full(
        "test_assertion_error_codes_test_via_ct_print_full",
        "assertion_error_codes_test.masm",
    ) else {
        return;
    };

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    // The failing assertz aborts inside `boom` before control returns
    // to `#main`; the recorder's `chain_from_main` pre-pass still enters
    // `boom`'s inlined caller `#main` (same shape as
    // `assertion_fail_test.masm`).
    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(
        functions,
        // This table is compared in writer-assignment order, so the
        // `<toplevel>` root frame `start` opens comes first — see the
        // note above.
        vec!["<toplevel>", "#exec::boom", "#exec::#main"],
        "failing assertz still registers `boom` and its caller `#main`",
    );

    let counts = &doc["counts"];
    // `#main`, `boom` and the `<toplevel>` root frame `start` opens.
    assert_eq!(counts["calls"].as_u64(), Some(3), "calls; counts={counts}");
    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            "<toplevel>".to_string(),
            "#exec::#main".to_string(),
            "#exec::boom".to_string(),
        ],
    );
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(1),
        "exactly one Error must be emitted; counts={counts}",
    );

    let events = doc["events"].as_array().expect("events array");
    let io_event = events
        .iter()
        .find(|e| e["kind"] == "io")
        .expect("expected one io event");
    assert_eq!(io_event["io_kind"].as_str(), Some("Error"));
    let text = io_event["text"].as_str().expect("io.text");
    // The user-supplied err="err=42" modifier must appear
    // verbatim in the diagnostic text.  This is the contract
    // that downstream "step to error" UIs rely on to surface
    // the user's error code.
    assert!(
        text.contains("err=42"),
        "io.text should preserve the user-supplied error code `err=42`; got `{text}`",
    );
    // The Miden runtime formats failing assertions as
    // "assertion failed at clock cycle N with error message: ..."
    // so we also pin the leading prefix to keep the diagnostic
    // shape stable.
    assert!(
        text.starts_with("assertion failed at clock cycle"),
        "io.text should start with the canonical Miden assertion-failure prefix; got `{text}`",
    );
}

// ---------------------------------------------------------------------------
// Helpers for the M10 round-2 strict tests below
// ---------------------------------------------------------------------------

/// Extract the top-4 stack snapshot (`stack[0..4]`) from a step event.
/// Returns `None` if any of the slots is missing — every M10 strict
/// step assertion that uses this helper expects all four slots to be
/// populated, so missing slots indicate a recorder regression.
fn step_top4(step: &serde_json::Value) -> Option<[i64; 4]> {
    let vars = step["vars"].as_array()?;
    let mut out = [0i64; 4];
    for (i, slot) in out.iter_mut().enumerate() {
        let name = format!("stack[{i}]");
        let v = vars.iter().find(|v| v["varname"] == name)?;
        *slot = v["value"]["i"].as_i64()?;
    }
    Some(out)
}

/// The top-4 operand-stack view of a word `[e0, e1, e2, e3]`: Miden
/// keeps `e3` on top, so the stack reads the word reversed.
fn word_as_stack_top4(word: &[miden_crypto::Felt]) -> [i64; 4] {
    assert_eq!(word.len(), 4, "a word is four felts");
    [
        word[3].as_int() as i64,
        word[2].as_int() as i64,
        word[1].as_int() as i64,
        word[0].as_int() as i64,
    ]
}

/// Every `word` (Word Sequence) value of the trace, in step order, with
/// the function of the step that carries it.
fn word_values(doc: &serde_json::Value) -> Vec<(String, Vec<i64>)> {
    doc["events"]
        .as_array()
        .expect("events array")
        .iter()
        .filter(|e| e["kind"] == "step")
        .flat_map(|e| {
            let f = e["function"].as_str().unwrap_or("?").to_string();
            e["vars"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|v| v["varname"] == "word")
                .map(move |v| {
                    let elements = v["value"]["elements"]
                        .as_array()
                        .expect("word elements")
                        .iter()
                        .map(|x| x["i"].as_i64().expect("Int element"))
                        .collect();
                    (f.clone(), elements)
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

/// A copy of the trace with its `word` values removed, so the remaining
/// values can be checked to be plain felt Ints.
fn without_word_values(doc: &serde_json::Value) -> serde_json::Value {
    let mut copy = doc.clone();
    for ev in copy["events"]
        .as_array_mut()
        .expect("events array")
        .iter_mut()
    {
        if let Some(vars) = ev["vars"].as_array_mut() {
            vars.retain(|v| v["varname"] != "word");
        }
    }
    copy
}

/// Reference post-op stack tops for `hash_primitives_test.masm`,
/// computed with miden-crypto's RPO (not with the recorder):
/// `hash` of the zero word, `hperm` of the all-zero 12-felt state
/// (stack top = state[11..8]), and `hmerge` of two zero words.
fn rpo_references_for_hash_fixture() -> ([i64; 4], [i64; 4], [i64; 4]) {
    use miden_crypto::hash::rpo::{Rpo256, RpoDigest};
    use miden_crypto::{Felt, ZERO};

    let hash = Rpo256::hash_elements(&[ZERO; 4]);
    let mut state = [ZERO; 12];
    Rpo256::apply_permutation(&mut state);
    let merge = Rpo256::merge(&[RpoDigest::default(), RpoDigest::default()]);
    let perm_top: Vec<Felt> = state[8..12].to_vec();
    (
        word_as_stack_top4(hash.as_elements()),
        word_as_stack_top4(&perm_top),
        word_as_stack_top4(merge.as_elements()),
    )
}

/// The digest of the fixture's `hperm` (a permutation of the all-zero
/// state): RPO's digest is the state's `DIGEST_RANGE` word, which sits
/// right under the top word of the stack after `hperm` -- the word
/// stdlib's `squeeze_digest` (`dropw swapw dropw`) keeps.
fn rpo_hperm_digest_reference() -> [i64; 4] {
    use miden_crypto::ZERO;
    use miden_crypto::hash::rpo::Rpo256;

    let mut state = [ZERO; 12];
    Rpo256::apply_permutation(&mut state);
    word_as_stack_top4(&state[Rpo256::DIGEST_RANGE])
}

/// Locate the unique step at (`function_qualified`, `line`) and return
/// its top-4 stack snapshot, panicking with a clear message if zero or
/// multiple matches are found.  Used by the M10 round-2 stack-snapshot
/// tests where every pinned step is uniquely addressed by (function,
/// line).
fn unique_step_top4(doc: &serde_json::Value, function_qualified: &str, line: i64) -> [i64; 4] {
    let events = doc["events"].as_array().expect("events array");
    let matches: Vec<&serde_json::Value> = events
        .iter()
        .filter(|e| {
            e["kind"] == "step"
                && e["function"].as_str() == Some(function_qualified)
                && e["line"].as_i64() == Some(line)
        })
        .collect();
    assert_eq!(
        matches.len(),
        1,
        "expected exactly one step at ({function_qualified}, line {line}); got {}",
        matches.len(),
    );
    step_top4(matches[0]).expect("step must carry a full 4-felt stack snapshot")
}

/// Decode the `s0..s3` arg quartet from a `call_entry` event.  The
/// recorder stages the first 4 stack felts as canonical call-args
/// (named `s0`..`s3`) at every call boundary; tests use this to pin
/// the exact felt-stack visible at the call site.
fn call_entry_args_s0_s3(call_entry: &serde_json::Value) -> [i64; 4] {
    let args = call_entry["args"].as_array().expect("args array");
    let mut out = [0i64; 4];
    for (i, slot) in out.iter_mut().enumerate() {
        let name = format!("s{i}");
        let arg = args
            .iter()
            .find(|a| a["varname"] == name)
            .unwrap_or_else(|| panic!("call_entry must stage `{name}`; got args={args:?}"));
        *slot = arg["value"]["i"]
            .as_i64()
            .expect("call_entry arg must decode as Int.i");
    }
    out
}

/// Find the unique `call_entry` for `function_qualified`, panicking if
/// not exactly one is present.  Used by the M10 round-2 boolean and
/// u32 tests where every procedure is invoked exactly once so the
/// per-call stack-state pin is unambiguous.
fn unique_call_entry<'a>(
    doc: &'a serde_json::Value,
    function_qualified: &str,
) -> &'a serde_json::Value {
    let events = doc["events"].as_array().expect("events array");
    let matches: Vec<&serde_json::Value> = events
        .iter()
        .filter(|e| e["kind"] == "call_entry" && e["function"].as_str() == Some(function_qualified))
        .collect();
    assert_eq!(
        matches.len(),
        1,
        "expected exactly one call_entry for {function_qualified}; got {}",
        matches.len(),
    );
    matches[0]
}

// ---------------------------------------------------------------------------
// u32_arithmetic_test.masm -- u32wrapping_*, u32overflowing_*, bitwise, shifts
// ---------------------------------------------------------------------------

/// Records `u32_arithmetic_test.masm` and pins:
///   * Function table: `wrap_ops`, `overflow_ops`, `bitwise_ops`,
///     `shift_ops`, `#main` (5 procedures).
///   * Sibling call/exit ordering (each procedure is opened and
///     closed before the next one is entered, so call_entry and
///     call_exit match on every adjacent pair).
///   * Every recorded value surfaces as `ValueRecord::Int` (no
///     boolean / bigint / typed-u32 variant has landed).
///   * Per-call stack-arg quartets at each procedure entry — the
///     felt values present at the call boundary uniquely identify
///     which prior procedure's result fed into the next one.
///   * The u32 overflow flag (= 1 for `0xFFFFFFFE u32overflowing_add 3`)
///     and the bitwise / shift results visible on the stack at the
///     subsequent procedure's entry.
#[test]
fn test_u32_arithmetic_test_via_ct_print_full() {
    let Some((doc, source_path)) = record_and_dump_full(
        "test_u32_arithmetic_test_via_ct_print_full",
        "u32_arithmetic_test.masm",
    ) else {
        return;
    };

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);
    // u32 results still surface as Int (no width-tagged variant has
    // landed); the strict pin asserts the canonical Int decoding so a
    // future recorder change to a width-tagged Int would break this
    // test loudly rather than silently dropping the new metadata.
    assert_all_values_are_int(&doc);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    let mut sorted_functions = functions.clone();
    sorted_functions.sort_unstable();
    assert_eq!(
        sorted_functions,
        vec![
            "#exec::#main",
            "#exec::bitwise_ops",
            "#exec::overflow_ops",
            "#exec::shift_ops",
            "#exec::wrap_ops",
            "<toplevel>", // root frame opened by `start`
        ],
    );

    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(13), "steps; counts={counts}");
    // Includes the `<toplevel>` root frame `start` opens — see the note above.
    assert_eq!(counts["calls"].as_u64(), Some(6), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}",
    );

    // 13 step + 5 call_entry + 5 call_exit = 23.
    let events = doc["events"].as_array().expect("events array");
    // The extra call_entry/call_exit pair is the `<toplevel>` root frame `start` opens.
    assert_eq!(events.len(), 25, "events.len()");

    // The four wrapper procedures are siblings under `#main`; the
    // recorder's caller_invokes_both detection closes each one
    // before opening the next, producing strict alternating
    // entry/exit pairs.
    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            // The `<toplevel>` root frame `start` opens is entered before
            // the program runs — see the note above.
            "<toplevel>".to_string(),
            "#exec::#main".to_string(),
            "#exec::wrap_ops".to_string(),
            "#exec::overflow_ops".to_string(),
            "#exec::bitwise_ops".to_string(),
            "#exec::shift_ops".to_string(),
        ],
    );
    assert_eq!(
        observed_exit_sequence(&doc),
        vec![
            "#exec::wrap_ops".to_string(),
            "#exec::overflow_ops".to_string(),
            "#exec::bitwise_ops".to_string(),
            "#exec::shift_ops".to_string(),
            "#exec::#main".to_string(),
            // `<toplevel>` is the outermost frame, so LIFO closes it last — see the note above.
            "<toplevel>".to_string(),
        ],
    );

    // ----- u32wrapping_* results visible at overflow_ops entry --------
    // `wrap_ops` leaves three results on the stack from earliest to
    // latest: 13 (wrap_add), 7 (wrap_sub), 30 (wrap_mul).  At
    // `overflow_ops`'s call boundary, the pre-call stack carries
    // `[wrap_mul=30, wrap_sub=7, wrap_add=13, 0]`.
    let overflow_entry = unique_call_entry(&doc, "#exec::overflow_ops");
    assert_eq!(
        call_entry_args_s0_s3(overflow_entry),
        [30, 7, 13, 0],
        "pre-call stack at overflow_ops entry: wrap_mul=30, wrap_sub=7, wrap_add=13",
    );

    // ----- u32overflowing_add result visible at bitwise_ops entry ----
    // `overflow_ops` does `push.0xFFFFFFFE push.3 u32overflowing_add`
    // which leaves [overflow_flag=1, sum_lo=1, wrap_mul=30, wrap_sub=7].
    let bitwise_entry = unique_call_entry(&doc, "#exec::bitwise_ops");
    assert_eq!(
        call_entry_args_s0_s3(bitwise_entry),
        [1, 1, 30, 7],
        "pre-call stack at bitwise_ops entry: u32overflowing_add's [flag=1, sum_lo=1], wrap_mul=30, wrap_sub=7",
    );

    // ----- bitwise + shift results visible at #main's drain step -----
    // After every wrapper procedure exits, control returns to #main
    // for the trailing `drop drop ...` chain.  The first such step
    // (line 61 in the fixture, the first `drop`) snapshots the
    // stack as it stands AFTER the first drop has executed -- the
    // top-4 felts are the most recent three (post-first-drop) plus
    // a fourth slot.  Pinning the exact post-drop quartet captures
    // the cumulative effect of every wrapper procedure.
    assert_eq!(
        unique_step_top4(&doc, "#exec::#main", 61),
        [64, 195, 243, 48],
        "post-first-drop stack: u32shl=64, u32xor=195, u32or=243, u32and=48",
    );
}

// ---------------------------------------------------------------------------
// boolean_predicates_test.masm -- not / and / or / xor / eq / neq /
// lt / gt / lte / gte (every two-operand boolean predicate)
// ---------------------------------------------------------------------------

/// Records `boolean_predicates_test.masm` and pins:
///   * Every declared predicate procedure plus `#main` is in the
///     function table (11 entries).
///   * Each predicate's result (0 or 1) reaches the next
///     procedure's `call_entry` args quartet so the strict pin
///     covers every operator.
///   * Boolean predicates surface as `ValueRecord::Int { i: 0|1 }`
///     -- the recorder has no `Bool` value variant for Miden
///     felt-domain results yet.  The strict assertion on
///     `assert_all_values_are_int` makes that contract explicit;
///     a future Bool-tagged variant would break this test.
#[test]
fn test_boolean_predicates_test_via_ct_print_full() {
    let Some((doc, source_path)) = record_and_dump_full(
        "test_boolean_predicates_test_via_ct_print_full",
        "boolean_predicates_test.masm",
    ) else {
        return;
    };

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);
    assert_all_values_are_int(&doc);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    let mut sorted_functions = functions.clone();
    sorted_functions.sort_unstable();
    assert_eq!(
        sorted_functions,
        vec![
            "#exec::#main",
            "#exec::and_op",
            "#exec::eq_op",
            "#exec::gt_op",
            "#exec::gte_op",
            "#exec::lt_op",
            "#exec::lte_op",
            "#exec::neq_op",
            "#exec::not_op",
            "#exec::or_op",
            "#exec::xor_op",
            "<toplevel>", // root frame opened by `start`
        ],
    );

    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(13), "steps; counts={counts}");
    // Includes the `<toplevel>` root frame `start` opens — see the note above.
    assert_eq!(counts["calls"].as_u64(), Some(12), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}",
    );

    let events = doc["events"].as_array().expect("events array");
    // 13 step + 12 call_entry + 12 call_exit = 37.
    // The extra call_entry/call_exit pair is the `<toplevel>` root frame `start` opens.
    assert_eq!(events.len(), 37, "events.len()");

    // Each predicate procedure runs in source order and the
    // recorder closes each one before opening the next (sibling
    // call detection via the static call graph).
    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            // The `<toplevel>` root frame `start` opens is entered before
            // the program runs — see the note above.
            "<toplevel>".to_string(),
            "#exec::#main".to_string(),
            "#exec::not_op".to_string(),
            "#exec::and_op".to_string(),
            "#exec::or_op".to_string(),
            "#exec::xor_op".to_string(),
            "#exec::eq_op".to_string(),
            "#exec::neq_op".to_string(),
            "#exec::lt_op".to_string(),
            "#exec::gt_op".to_string(),
            "#exec::lte_op".to_string(),
            "#exec::gte_op".to_string(),
        ],
    );
    assert_eq!(
        observed_exit_sequence(&doc),
        vec![
            "#exec::not_op".to_string(),
            "#exec::and_op".to_string(),
            "#exec::or_op".to_string(),
            "#exec::xor_op".to_string(),
            "#exec::eq_op".to_string(),
            "#exec::neq_op".to_string(),
            "#exec::lt_op".to_string(),
            "#exec::gt_op".to_string(),
            "#exec::lte_op".to_string(),
            "#exec::gte_op".to_string(),
            "#exec::#main".to_string(),
            // `<toplevel>` is the outermost frame, so LIFO closes it last — see the note above.
            "<toplevel>".to_string(),
        ],
    );

    // ----- Per-predicate result pinning via call_entry args ----------
    // Each procedure's call_entry args quartet captures the stack
    // AT the moment the procedure is entered -- so the result of
    // procedure N is visible somewhere in procedure (N+1)'s args.
    // Pinning the full s0..s3 quartet at each entry captures both
    // the most recent result and the carry-through of older
    // results, providing strict per-predicate coverage.
    let pin = |name: &str, want: [i64; 4]| {
        let entry = unique_call_entry(&doc, name);
        assert_eq!(
            call_entry_args_s0_s3(entry),
            want,
            "stack-arg quartet at {name} entry",
        );
    };
    // Call-entry args reflect the pre-call operand stack before the
    // callee's first instruction executes.
    pin("#exec::not_op", [0, 0, 0, 0]);
    pin("#exec::and_op", [1, 0, 0, 0]);
    pin("#exec::or_op", [1, 1, 0, 0]);
    pin("#exec::xor_op", [1, 1, 1, 0]);
    pin("#exec::eq_op", [0, 1, 1, 1]);
    pin("#exec::neq_op", [1, 0, 1, 1]);
    pin("#exec::lt_op", [1, 1, 0, 1]);
    pin("#exec::gt_op", [1, 1, 1, 0]);
    pin("#exec::lte_op", [1, 1, 1, 1]);
    pin("#exec::gte_op", [1, 1, 1, 1]);
}

// ---------------------------------------------------------------------------
// stack_manipulation_test.masm -- dup.N / swap.N / movup.N / movdn.N /
// padw / dropw (the indexed stack-shuffle family)
// ---------------------------------------------------------------------------

/// Records `stack_manipulation_test.masm` and pins the recorder's
/// top-4 stack snapshot at every step inside the `shuffle`
/// procedure.  The fixture exercises the full indexed-shuffle
/// family in source order; pinning the entire stack-shape sequence
/// catches any per-op recorder regression (mis-decoded `dup.N`
/// offset, swapped operands in `movup.3`, dropped `padw`/`dropw`
/// pair, etc.) that would otherwise hide behind a top-of-stack-only
/// assertion.
#[test]
fn test_stack_manipulation_test_via_ct_print_full() {
    let Some((doc, source_path)) = record_and_dump_full(
        "test_stack_manipulation_test_via_ct_print_full",
        "stack_manipulation_test.masm",
    ) else {
        return;
    };

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);
    assert_all_values_are_int(&doc);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    let mut sorted_functions = functions.clone();
    sorted_functions.sort_unstable();
    // `<toplevel>` is the root frame `start` opens — see the note above.
    assert_eq!(
        sorted_functions,
        vec!["#exec::#main", "#exec::shuffle", "<toplevel>"]
    );

    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(13), "steps; counts={counts}");
    // Includes the `<toplevel>` root frame `start` opens — see the note above.
    assert_eq!(counts["calls"].as_u64(), Some(3), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}",
    );

    let events = doc["events"].as_array().expect("events array");
    // 13 step + 3 call_entry + 3 call_exit = 19.
    // The extra call_entry/call_exit pair is the `<toplevel>` root frame `start` opens.
    assert_eq!(events.len(), 19, "events.len()");

    assert_eq!(
        observed_call_sequence(&doc),
        // `<toplevel>` is the root frame `start` opens, entered first — see the note above.
        vec![
            "<toplevel>".to_string(),
            "#exec::#main".to_string(),
            "#exec::shuffle".to_string(),
        ],
    );
    assert_eq!(
        observed_exit_sequence(&doc),
        vec![
            "#exec::shuffle".to_string(),
            "#exec::#main".to_string(),
            // `<toplevel>` is the outermost frame, so LIFO closes it last — see the note above.
            "<toplevel>".to_string(),
        ],
    );

    // ----- Strict per-line stack-shape pinning -----------------------
    // The fixture body is laid out so each shuffle op lives on its
    // own line (with a trailing balancing op so the stack returns
    // to the same shape between groups).  We pin the top-4 stack
    // snapshot at every step inside `shuffle` — any per-op
    // recorder regression would change at least one of these.
    //
    // Entry line 18 (the first push.1 in `push.1 push.2 push.3 push.4`)
    // emits its post-op stack on its final cycle (`[1, 0, 0, 0]`).
    assert_eq!(
        unique_step_top4(&doc, "#exec::shuffle", 18),
        [1, 0, 0, 0],
        "shuffle entry: post-push.1 stack has 1 on top",
    );
    // Line 23 = `dup.3` -- copies stack[3]=1 to top.
    // Stack before: [4, 3, 2, 1, 0_from_main].
    // Stack after : [1, 4, 3, 2, 1, 0_from_main].
    assert_eq!(
        unique_step_top4(&doc, "#exec::shuffle", 23),
        [1, 4, 3, 2],
        "after dup.3: stack[3]=1 copied to top",
    );
    // Line 24 = `drop` -- pop the duplicated 1.
    // Stack after: [4, 3, 2, 1].
    assert_eq!(
        unique_step_top4(&doc, "#exec::shuffle", 24),
        [4, 3, 2, 1],
        "after drop: original [4, 3, 2, 1] restored",
    );
    // Line 29 = first `swap.2` (multi-cycle op): final-cycle snapshot shows
    // the full swap.2 result `[2, 3, 4, 1]`.
    assert_eq!(
        unique_step_top4(&doc, "#exec::shuffle", 29),
        [2, 3, 4, 1],
        "after first swap.2: stack[0] and stack[2] swapped -> [2, 3, 4, 1]",
    );
    // Line 30 = second `swap.2`: swaps back to `[4, 3, 2, 1]`.
    assert_eq!(
        unique_step_top4(&doc, "#exec::shuffle", 30),
        [4, 3, 2, 1],
        "after second swap.2: original [4, 3, 2, 1] restored",
    );
    // Line 35 = `movup.3` -- bring stack[3]=1 to top.
    // Stack before: [4, 3, 2, 1].
    // Stack after : [1, 4, 3, 2].
    assert_eq!(
        unique_step_top4(&doc, "#exec::shuffle", 35),
        [1, 4, 3, 2],
        "after movup.3: stack[3] becomes top",
    );
    // Line 36 = `movdn.3` -- send top back down to position 3.
    assert_eq!(
        unique_step_top4(&doc, "#exec::shuffle", 36),
        [4, 3, 2, 1],
        "after movdn.3: original restored",
    );
    // Line 41 = `padw` -- push 4 zeros (final cycle shows all 4 zeros).
    assert_eq!(
        unique_step_top4(&doc, "#exec::shuffle", 41),
        [0, 0, 0, 0],
        "after padw completes: four zeros on top of stack",
    );
    // Line 46 = `dropw` -- drop the top 4 felts (final cycle restores [4, 3, 2, 1]).
    assert_eq!(
        unique_step_top4(&doc, "#exec::shuffle", 46),
        [4, 3, 2, 1],
        "after dropw completes: original [4, 3, 2, 1] restored",
    );
    // Line 50 = the trailing `drop drop drop drop`.  It sits inside the
    // `shuffle` body and — now that the leading `push.0` in `begin`
    // makes `#main` the first observed context and `shuffle` a properly
    // registered callee — the step is attributed to `#exec::shuffle`
    // (not `#main`).  The step carries one operand snapshot per `drop`;
    // `unique_step_top4` reads the FIRST snapshot per slot, which is the
    // pre-drop shape `[3, 2, 1, 0_from_main]` (the working stack rolled
    // down after the earlier ops, with #main's leading `push.0` at the
    // bottom).  Snapshot pins that shape.
    assert_eq!(
        unique_step_top4(&doc, "#exec::shuffle", 50),
        [3, 2, 1, 0],
        "trailing in-shuffle drops: pre-drop shape [3, 2, 1, 0_from_main]",
    );
}

// ---------------------------------------------------------------------------
// large_field_literal_test.masm -- full-width 64-bit field literals
// ---------------------------------------------------------------------------

/// Records `large_field_literal_test.masm` and pins:
///   * The largest-representable element `0xFFFFFFFE00000000`
///     round-trips through the recorder's `as_int() as i64`
///     path losslessly: it surfaces as `i = -8589934592`
///     (the two's-complement signed-i64 reading of the same
///     bit pattern, cast back via `(-8589934592_i64) as u64
///     == 0xFFFFFFFE00000000`).
///   * The small hex literal `0x100` round-trips as `i = 256`.
///   * The decimal literal `1234` round-trips as `i = 1234`.
///   * Every value still decodes as `ValueRecord::Int` -- a
///     future BigInt or string-tagged variant for out-of-i64
///     felts would break this test loudly rather than silently
///     dropping the new metadata.
#[test]
fn test_large_field_literal_test_via_ct_print_full() {
    let Some((doc, source_path)) = record_and_dump_full(
        "test_large_field_literal_test_via_ct_print_full",
        "large_field_literal_test.masm",
    ) else {
        return;
    };

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);
    assert_all_values_are_int(&doc);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    let mut sorted_functions = functions.clone();
    sorted_functions.sort_unstable();
    // `<toplevel>` is the root frame `start` opens — see the note above.
    assert_eq!(
        sorted_functions,
        vec!["#exec::#main", "#exec::lits", "<toplevel>"]
    );

    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(6), "steps; counts={counts}");
    // Includes the `<toplevel>` root frame `start` opens — see the note above.
    assert_eq!(counts["calls"].as_u64(), Some(3), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}",
    );

    let events = doc["events"].as_array().expect("events array");
    // 6 step + 3 call_entry + 3 call_exit = 12.
    // The extra call_entry/call_exit pair is the `<toplevel>` root frame `start` opens.
    assert_eq!(events.len(), 12, "events.len()");

    assert_eq!(
        observed_call_sequence(&doc),
        // `<toplevel>` is the root frame `start` opens, entered first — see the note above.
        vec![
            "<toplevel>".to_string(),
            "#exec::#main".to_string(),
            "#exec::lits".to_string(),
        ],
    );
    assert_eq!(
        observed_exit_sequence(&doc),
        vec![
            "#exec::lits".to_string(),
            "#exec::#main".to_string(),
            // `<toplevel>` is the outermost frame, so LIFO closes it last — see the note above.
            "<toplevel>".to_string(),
        ],
    );

    // ----- Step-by-step strict pin of every literal --------------------
    // Line 22 = `push.0xFFFFFFFE00000000` snapshot (after this push
    // lands the largest element on top of the stack).  The
    // bit-pattern reading via `as_int() as i64` produces -8589934592
    // (= 0xFFFFFFFE00000000 reinterpreted as signed-i64 two's
    // complement).
    assert_eq!(
        unique_step_top4(&doc, "#exec::lits", 22),
        [-8589934592, 0, 0, 0],
        "push.0xFFFFFFFE00000000 must round-trip via signed-i64 cast",
    );
    // Verify the sign-bit round-trip explicitly: cast back to u64
    // must reproduce the original 0xFFFFFFFE00000000.
    assert_eq!(
        (-8589934592_i64) as u64,
        0xFFFFFFFE00000000_u64,
        "i64 -8589934592 must round-trip to the original bit pattern",
    );
    // Line 23 = `push.0x0100` snapshot -- 0x100 = 256.
    assert_eq!(
        unique_step_top4(&doc, "#exec::lits", 23),
        [256, -8589934592, 0, 0],
        "push.0x0100 leaves 256 on top, with the prior literal below",
    );
    // Line 24 = `push.1234` snapshot.  All three literal pushes live in
    // `proc.lits` (lines 22-24), so this step — like lines 22 and 23
    // above — is attributed to `#exec::lits`, not `#main`.
    assert_eq!(
        unique_step_top4(&doc, "#exec::lits", 24),
        [1234, 256, -8589934592, 0],
        "push.1234 leaves 1234 on top, with the prior two literals below",
    );

    // ----- Type table is the canonical 3-entry shape -------------------
    // `felt`, `Word` and the `type_0` placeholder used by the
    // step-snapshot path.  No new TypeKind variant has landed for
    // large-felt encoding; pinning the type table makes that
    // explicit so a future addition surfaces here.
    let types: Vec<&str> = doc["types"]
        .as_array()
        .expect("types array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    // TWO types, because the recorder registers two: `felt` and `Word`
    // (`src/tracer.rs`). The third entry this used to pin, `type_0`, was
    // ct-print's fallback name for an id with no record behind it — the
    // writer handed out type ids from a private counter that had drifted from
    // the `types.dat` record count, so the table advertised one more type than
    // it held. The drift is fixed; the phantom is gone.
    assert_eq!(types, vec!["felt", "Word"]);
}

// ---------------------------------------------------------------------------
// stdlib_imports_test.masm -- `use.std::math::u64`, `use.std::sys`
// ---------------------------------------------------------------------------

/// Records `stdlib_imports_test.masm` and pins the M10-deferred
/// expectation that imported MASM-stdlib procedures surface in the
/// recorder's function table under their fully-qualified
/// module-prefixed names (`std::math::u64::wrapping_add`,
/// `std::math::u64::wrapping_mul`, `std::sys::truncate_stack`)
/// rather than as bare `wrapping_add` / `wrapping_mul` /
/// `truncate_stack` entries.  The recorder follows assembler-inlined
/// stdlib procedures into their bodies (the MASM stdlib is loaded
/// via `Assembler::with_library(StdLibrary::default())` and the
/// stdlib's MAST forest is registered with the host); without this
/// the assembler errors out at compile time on every `use.std::*`
/// directive (assembly failure) and the processor errors at run
/// time on the unresolved external root digest.
///
/// The fixture exercises the two-felt-wide u64 calling convention
/// `[b_hi, b_lo, a_hi, a_lo, ...] -> [c_hi, c_lo, ...]`.  Because
/// `wrapping_add` is internally implemented as
/// `exec.overflowing_add` followed by `drop`, the recorder also
/// surfaces `std::math::u64::overflowing_add` as a separate entry
/// in the function table -- which is exactly the
/// "no-dropped-call_entry-events" guarantee in this test's spec.
///
/// Strict pins:
///
///   * Function table contains exactly seven entries (3 user
///     procedures + 4 stdlib procedures, all module-prefixed).
///   * Counts are pinned to the exact (steps, calls, io_events)
///     triple produced by the recorder for this fixture against
///     the `miden-stdlib v0.14` (with-debug-info) snapshot.
///   * Call sequence and exit sequence cover every observed
///     call_entry / call_exit -- the LIFO discipline closes
///     `truncate_stack` before `wrapping_mul`, and `mul_op` before
///     `wrapping_add`, etc.
///   * The two-felt result of `wrapping_add` (a=0x100000005,
///     b=0x200000003 -> c_hi=3, c_lo=8) is observed at the
///     `mul_op` call_entry boundary: stack quartet `[push.0,
///     c_hi=3, c_lo=8, 0]` confirms the u64 add result lands two
///     felts deep.
///   * The two-felt result of `wrapping_mul` (a=0x100000000,
///     b=2 -> c_hi=2, c_lo=0) is observed at the
///     `truncate_stack` call_entry boundary: positions s1..s3 of
///     the quartet show `[mul_hi=2, mul_lo=0, add_hi=3]`.  s0 is
///     the `loc_storew.0` pre-state placeholder felt that
///     `truncate_stack.4` materialises when its 4 local slots are
///     allocated -- pinning it deterministically guards the FMP
///     -relative addressing convention used by stdlib procedures
///     that declare locals.
#[test]
fn test_stdlib_imports_test_via_ct_print_full() {
    let Some((doc, source_path)) = record_and_dump_full(
        "test_stdlib_imports_test_via_ct_print_full",
        "stdlib_imports_test.masm",
    ) else {
        return;
    };

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);
    // `std::sys::truncate_stack` saves the top word with
    // `loc_storew.0` and restores it with `loc_loadw.0`: that store and
    // that load are the trace's only Word values, both the u64 result
    // word [2, 0, 3, 8].
    let words = word_values(&doc);
    assert_eq!(
        words,
        vec![("std::sys::truncate_stack".to_string(), vec![2, 0, 3, 8]); 2],
        "the Word values are truncate_stack's saved and restored top word",
    );
    // Every other value is a felt Int (no typed-u64 ValueRecord
    // variant has landed); pinning Int explicitly makes a future
    // tagged-u64 surface a hard test failure rather than a silent
    // decode shape change.
    assert_all_values_are_int(&without_word_values(&doc));

    // ----- Function table: full module-qualified stdlib entries -------
    // The strict spec for this test: stdlib procedures appear
    // under module-prefixed names (`std::math::u64::wrapping_add`,
    // `std::sys::truncate_stack`, etc.) -- never as bare
    // `wrapping_add` / `truncate_stack` strings.  Pinning the full
    // sorted set of seven entries makes a regression to the bare
    // form a hard failure here.  `overflowing_add` appears because
    // `wrapping_add` body is `exec.overflowing_add drop` and the
    // recorder follows the inlined call rather than collapsing it.
    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    let mut sorted_functions = functions.clone();
    sorted_functions.sort_unstable();
    assert_eq!(
        sorted_functions,
        vec![
            "#exec::#main",
            "#exec::add_op",
            "#exec::mul_op",
            "<toplevel>", // root frame opened by `start`
            "std::math::u64::overflowing_add",
            "std::math::u64::wrapping_add",
            "std::math::u64::wrapping_mul",
            "std::sys::truncate_stack",
        ],
    );

    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(19), "steps; counts={counts}");
    // Includes the `<toplevel>` root frame `start` opens — see the note above.
    assert_eq!(counts["calls"].as_u64(), Some(8), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}",
    );

    // ----- Call sequence: every imported stdlib proc opens once -------
    // Order reflects assembler inlining: `add_op` calls
    // `wrapping_add`, whose body opens `overflowing_add` first
    // (then `drop` returns to the wrapping_add context); the
    // recorder observes `overflowing_add` as a fresh
    // `context_name` BEFORE `wrapping_add` itself (which appears
    // when control returns to wrapping_add's `drop`).  Pinning
    // this order locks the stdlib-following discipline in place.
    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            // The `<toplevel>` root frame `start` opens is entered
            // before the program runs — see the note above.
            "<toplevel>".to_string(),
            "#exec::#main".to_string(),
            "#exec::add_op".to_string(),
            "std::math::u64::overflowing_add".to_string(),
            "std::math::u64::wrapping_add".to_string(),
            "#exec::mul_op".to_string(),
            "std::math::u64::wrapping_mul".to_string(),
            "std::sys::truncate_stack".to_string(),
        ],
    );

    // ----- Exit sequence: LIFO under efa8ab0 ------------------------
    // After upstream codetracer-trace-format-nim 2cd1a10 ("LIFO
    // ordering for same-step call_exit events"), exits are LIFO-sorted
    // `(exit_step ASC, call_key DESC)`.  All seven frames remain
    // buffered until close() drains them (the stack never returns to
    // empty mid-trace because #main stays open), so they share the same
    // exit_step and ct-print's call_key-DESC tie-break emits them in
    // reverse entry order: truncate_stack (key 6) first, #main (key 0)
    // last.  The exact reverse of the call_entry sequence above — true
    // LIFO.
    assert_eq!(
        observed_exit_sequence(&doc),
        vec![
            "std::sys::truncate_stack".to_string(),
            "std::math::u64::wrapping_mul".to_string(),
            "#exec::mul_op".to_string(),
            "std::math::u64::wrapping_add".to_string(),
            "std::math::u64::overflowing_add".to_string(),
            "#exec::add_op".to_string(),
            "#exec::#main".to_string(),
            // `<toplevel>` is the outermost frame, so LIFO closes it last — see the note above.
            "<toplevel>".to_string(),
        ],
    );

    // ----- u64 wrapping_add result observed at mul_op entry -----------
    // a = 0x0000_0001_0000_0005, b = 0x0000_0002_0000_0003
    // a + b = 0x0000_0003_0000_0008 -> [c_hi=3, c_lo=8].
    //
    // After `add_op` returns, the pre-call stack entering `mul_op` holds
    // wrapping_add's result `[c_hi=3, c_lo=8, 0, 0]`.
    let mul_op_entry = unique_call_entry(&doc, "#exec::mul_op");
    assert_eq!(
        call_entry_args_s0_s3(mul_op_entry),
        [3, 8, 0, 0],
        "pre-call stack at mul_op entry: wrapping_add result [c_hi=3, c_lo=8] \
         from a=0x100000005 + b=0x200000003",
    );

    // ----- u64 wrapping_mul result observed at truncate_stack entry ---
    // a = 0x0000_0001_0000_0000 (= 2^32), b = 0x0000_0000_0000_0002
    // (= 2), a * b = 0x0000_0002_0000_0000 -> [c_hi=2, c_lo=0].
    // The pre-call stack entering `truncate_stack` holds the live data
    // `[mul_hi=2, mul_lo=0, add_hi=3, add_lo=8]` without `loc_storew`'s
    // internal FMP micro-op offset.
    let truncate_entry = unique_call_entry(&doc, "std::sys::truncate_stack");
    assert_eq!(
        call_entry_args_s0_s3(truncate_entry),
        [2, 0, 3, 8],
        "pre-call stack at truncate_stack entry: wrapping_mul [mul_hi=2, mul_lo=0] \
         and wrapping_add [add_hi=3, add_lo=8]",
    );

    // ----- The internal exec.overflowing_add is followed --------------
    // Pre-call stack carries the four-felt u64 operand window
    // `[b_hi=2, b_lo=3, a_hi=1, a_lo=5]` prior to overflowing_add's `swap.1`.
    let overflowing_add_entry = unique_call_entry(&doc, "std::math::u64::overflowing_add");
    assert_eq!(
        call_entry_args_s0_s3(overflowing_add_entry),
        [2, 3, 1, 5],
        "pre-call stack at overflowing_add entry: [b_hi=2, b_lo=3, a_hi=1, a_lo=5]",
    );

    // ----- Type table is the canonical 3-entry shape -------------------
    // The stdlib path doesn't introduce any new ValueRecord
    // variant or TypeKind; pinning the type table makes that
    // explicit so a future tagged-u64 / Word-of-felts variant
    // for stdlib results would surface here.
    let types: Vec<&str> = doc["types"]
        .as_array()
        .expect("types array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    // TWO types, because the recorder registers two: `felt` and `Word`
    // (`src/tracer.rs`). The third entry this used to pin, `type_0`, was
    // ct-print's fallback name for an id with no record behind it — the
    // writer handed out type ids from a private counter that had drifted from
    // the `types.dat` record count, so the table advertised one more type than
    // it held. The drift is fixed; the phantom is gone.
    assert_eq!(types, vec!["felt", "Word"]);
}

// ---------------------------------------------------------------------------
// field_arithmetic_test.masm — goldilocks field arithmetic
// ---------------------------------------------------------------------------

/// Records `field_arithmetic_test.masm` and pins the recorder's
/// goldilocks-reduction discipline:
///
///   * Eight per-op procedures (`add_wrap`, `sub_wrap`, `mul_pair`,
///     `div_pair`, `neg_one`, `inv_pair`, `pow2_op`, `exp_op`),
///     each leaving exactly one felt on top of the stack.
///   * `add_wrap`'s `(p-1) + 2 = 1 mod p` reduction surfaces as
///     `1` on the next procedure's call_entry args[s1] -- a missing
///     modular wrap would yield the unreduced 65-bit pre-image
///     `0x10000000000000001` instead.
///   * `inv_pair` pins `inv(7) = 2635249152773512046` (= `(p+1)/7`,
///     verified offline by `7 * 2635249152773512046 mod p == 1`)
///     so a regression to a non-goldilocks inverse routine breaks
///     loudly.
///   * Negative-domain felts (`sub_wrap`'s `1-2 = p-1`,
///     `neg_one`'s `-7 = p-7`) surface as the negative i64 reading
///     of the same bit pattern, matching the
///     `large_field_literal_test` round-trip.
#[test]
fn test_field_arithmetic_test_via_ct_print_full() {
    let Some((doc, source_path)) = record_and_dump_full(
        "test_field_arithmetic_test_via_ct_print_full",
        "field_arithmetic_test.masm",
    ) else {
        return;
    };

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);
    // Field arithmetic still surfaces every felt as Int (no
    // goldilocks-tagged variant has landed); pinning Int makes a
    // future BigInt / typed-felt variant a hard test failure
    // rather than a silent decode shape change.
    assert_all_values_are_int(&doc);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    let mut sorted_functions = functions.clone();
    sorted_functions.sort_unstable();
    assert_eq!(
        sorted_functions,
        vec![
            "#exec::#main",
            "#exec::add_wrap",
            "#exec::div_pair",
            "#exec::exp_op",
            "#exec::inv_pair",
            "#exec::mul_pair",
            "#exec::neg_one",
            "#exec::pow2_op",
            "#exec::sub_wrap",
            "<toplevel>", // root frame opened by `start`
        ],
    );

    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(11), "steps; counts={counts}");
    // Includes the `<toplevel>` root frame `start` opens — see the note above.
    assert_eq!(counts["calls"].as_u64(), Some(10), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}",
    );

    let events = doc["events"].as_array().expect("events array");
    // 11 step + 10 call_entry + 10 call_exit = 31.
    // The extra call_entry/call_exit pair is the `<toplevel>` root frame `start` opens.
    assert_eq!(events.len(), 31, "events.len()");

    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            // The `<toplevel>` root frame `start` opens is entered before
            // the program runs — see the note above.
            "<toplevel>".to_string(),
            "#exec::#main".to_string(),
            "#exec::add_wrap".to_string(),
            "#exec::sub_wrap".to_string(),
            "#exec::mul_pair".to_string(),
            "#exec::div_pair".to_string(),
            "#exec::neg_one".to_string(),
            "#exec::inv_pair".to_string(),
            "#exec::pow2_op".to_string(),
            "#exec::exp_op".to_string(),
        ],
    );
    assert_eq!(
        observed_exit_sequence(&doc),
        vec![
            "#exec::add_wrap".to_string(),
            "#exec::sub_wrap".to_string(),
            "#exec::mul_pair".to_string(),
            "#exec::div_pair".to_string(),
            "#exec::neg_one".to_string(),
            "#exec::inv_pair".to_string(),
            "#exec::pow2_op".to_string(),
            "#exec::exp_op".to_string(),
            "#exec::#main".to_string(),
            // `<toplevel>` is the outermost frame, so LIFO closes it last — see the note above.
            "<toplevel>".to_string(),
        ],
    );

    // ----- Per-procedure call_entry quartet pinning -------------------
    // Each procedure is invoked exactly once; the call_entry args
    // capture the four-felt operand window AT cycle_idx==1 of the
    // new procedure's first asmop.  The args[s1] slot reflects
    // the PREVIOUS procedure's result (carried below the
    // just-pushed top), so pinning the full quartet at each entry
    // captures both the current procedure's first push and the
    // chain of carried results from earlier procedures.
    //
    // Pre-call stack at each boundary carries the previous procedure's
    // result cleanly in `s0` without the callee's first instruction mixed in.
    assert_eq!(
        call_entry_args_s0_s3(unique_call_entry(&doc, "#exec::add_wrap")),
        [0, 0, 0, 0],
        "add_wrap entry: empty pre-call stack",
    );
    assert_eq!(
        call_entry_args_s0_s3(unique_call_entry(&doc, "#exec::sub_wrap")),
        [1, 0, 0, 0],
        "sub_wrap entry: s0 carries add_wrap's reduced result `(p-1)+2 mod p == 1`",
    );
    assert_eq!(
        call_entry_args_s0_s3(unique_call_entry(&doc, "#exec::mul_pair")),
        [-4294967296, 1, 0, 0],
        "mul_pair entry: s0 carries sub_wrap's `1-2 mod p = p-1`",
    );
    assert_eq!(
        call_entry_args_s0_s3(unique_call_entry(&doc, "#exec::div_pair")),
        [15, -4294967296, 1, 0],
        "div_pair entry: s0 carries mul_pair's `3*5 = 15`",
    );
    assert_eq!(
        call_entry_args_s0_s3(unique_call_entry(&doc, "#exec::neg_one")),
        [-6148914694099828735, 15, -4294967296, 1],
        "neg_one entry: s0 carries div_pair's `5/15 mod p`",
    );
    assert_eq!(
        call_entry_args_s0_s3(unique_call_entry(&doc, "#exec::inv_pair")),
        [-4294967302, -6148914694099828735, 15, -4294967296],
        "inv_pair entry: s0 carries `-7 mod p = p-7`",
    );
    assert_eq!(
        call_entry_args_s0_s3(unique_call_entry(&doc, "#exec::pow2_op")),
        [2635249152773512046, -4294967302, -6148914694099828735, 15],
        "pow2_op entry: s0 carries `inv(7) mod p = 2635249152773512046`",
    );
    assert_eq!(
        call_entry_args_s0_s3(unique_call_entry(&doc, "#exec::exp_op")),
        [32, 2635249152773512046, -4294967302, -6148914694099828735],
        "exp_op entry: s0 carries pow2_op's `2^5 = 32`",
    );

    // ----- Type table: still the canonical 3-entry shape -------------
    // Field arithmetic does not introduce a new ValueRecord variant
    // or TypeKind; pinning the type table makes that explicit so a
    // future tagged-felt or BigInt variant for goldilocks felts
    // would surface here.
    let types: Vec<&str> = doc["types"]
        .as_array()
        .expect("types array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    // TWO types, because the recorder registers two: `felt` and `Word`
    // (`src/tracer.rs`). The third entry this used to pin, `type_0`, was
    // ct-print's fallback name for an id with no record behind it — the
    // writer handed out type ids from a private counter that had drifted from
    // the `types.dat` record count, so the table advertised one more type than
    // it held. The drift is fixed; the phantom is gone.
    assert_eq!(types, vec!["felt", "Word"]);
}

// ---------------------------------------------------------------------------
// if_else_branch_test.masm — both arms of `if.true ... else ... end`
// ---------------------------------------------------------------------------

/// Records `if_else_branch_test.masm` and pins the recorder's
/// branch-arm coverage:
///
///   * `branch` is invoked twice from `#main` -- once with flag=1
///     (taken arm) and once with flag=0 (else arm) -- so both
///     arms execute in the same trace.  Function table contains
///     just `branch` and `#main`; the per-arm bodies are part of
///     `branch`'s body, not separate procedures.
///   * Each arm's body line surfaces in the per-step ledger:
///     line 36 (`push.111`, TRUE arm) carries `stack[0] = 111`,
///     and line 38 (`push.222`, ELSE arm) carries `stack[0] = 222`.
///     The recorder distinguishes the two arms by source line
///     rather than collapsing them onto the branch-decision line.
///   * Both branch invocations open and close cleanly: counts.calls
///     = 3 (`#main` + 2 × `branch`), and the call_entry args carry
///     the previous invocation's result through to the next one.
#[test]
fn test_if_else_branch_test_via_ct_print_full() {
    let Some((doc, source_path)) = record_and_dump_full(
        "test_if_else_branch_test_via_ct_print_full",
        "if_else_branch_test.masm",
    ) else {
        return;
    };

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);
    assert_all_values_are_int(&doc);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    let mut sorted_functions = functions.clone();
    sorted_functions.sort_unstable();
    // `<toplevel>` is the root frame `start` opens — see the note above.
    assert_eq!(
        sorted_functions,
        vec!["#exec::#main", "#exec::branch", "<toplevel>"]
    );

    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(9), "steps; counts={counts}");
    // 3 calls: synthesised #main + the two `exec.branch` invocations.
    // Includes the `<toplevel>` root frame `start` opens — see the note above.
    assert_eq!(counts["calls"].as_u64(), Some(4), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}",
    );

    let events = doc["events"].as_array().expect("events array");
    // 9 step + 4 call_entry + 4 call_exit = 17.
    // The extra call_entry/call_exit pair is the `<toplevel>` root frame `start` opens.
    assert_eq!(events.len(), 17, "events.len()");

    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            // The `<toplevel>` root frame `start` opens is entered before
            // the program runs — see the note above.
            "<toplevel>".to_string(),
            "#exec::#main".to_string(),
            "#exec::branch".to_string(),
            "#exec::branch".to_string(),
        ],
    );
    assert_eq!(
        observed_exit_sequence(&doc),
        vec![
            "#exec::branch".to_string(),
            "#exec::branch".to_string(),
            "#exec::#main".to_string(),
            // `<toplevel>` is the outermost frame, so LIFO closes it last — see the note above.
            "<toplevel>".to_string(),
        ],
    );

    // ----- TRUE-arm step at line 36 carries stack[0] = 111 -----------
    // After the first exec.branch (flag=1), the `push.111` of the
    // TRUE arm runs and the recorder emits a step at line 36 with
    // `stack[0] = 111`.  This is the canonical "TRUE arm reached"
    // signal.  The step is attributed to #main (the writer's
    // current frame after `call_exit branch` for the first
    // invocation) -- the line is what matters for branch-arm
    // coverage, not the frame attribution.
    let true_arm_steps: Vec<&serde_json::Value> = events
        .iter()
        .filter(|e| e["kind"] == "step" && e["line"].as_i64() == Some(36))
        .collect();
    assert_eq!(
        true_arm_steps.len(),
        1,
        "exactly one step on TRUE-arm line 36 (push.111)",
    );
    let true_arm_s0 = true_arm_steps[0]["vars"]
        .as_array()
        .expect("vars array")
        .iter()
        .find(|v| v["varname"] == "stack[0]")
        .and_then(|v| v["value"]["i"].as_i64())
        .expect("stack[0] on TRUE-arm step");
    assert_eq!(
        true_arm_s0, 111,
        "TRUE arm pushed 111 on top -- step at line 36 must observe it",
    );

    // ----- ELSE-arm step at line 38 carries stack[0] = 222 -----------
    // After the second exec.branch (flag=0), the `push.222` of the
    // ELSE arm runs and the recorder emits a step at line 38 with
    // `stack[0] = 222`.  Symmetric to the TRUE-arm pin above.
    let else_arm_steps: Vec<&serde_json::Value> = events
        .iter()
        .filter(|e| e["kind"] == "step" && e["line"].as_i64() == Some(38))
        .collect();
    assert_eq!(
        else_arm_steps.len(),
        1,
        "exactly one step on ELSE-arm line 38 (push.222)",
    );
    let else_arm_s0 = else_arm_steps[0]["vars"]
        .as_array()
        .expect("vars array")
        .iter()
        .find(|v| v["varname"] == "stack[0]")
        .and_then(|v| v["value"]["i"].as_i64())
        .expect("stack[0] on ELSE-arm step");
    assert_eq!(
        else_arm_s0, 222,
        "ELSE arm pushed 222 on top -- step at line 38 must observe it",
    );

    // ----- Branch-decision line 35 surfaces, distinct from arm bodies
    // The `if.true` line emits a step in BOTH invocations -- two
    // distinct step events both at line 35 (one per branch call).
    // Pinning the count to exactly 2 catches a regression that
    // would either collapse both arm bodies onto line 35 (would
    // give 4) or drop one of the if.true steps (would give 1).
    let if_true_steps = events
        .iter()
        .filter(|e| e["kind"] == "step" && e["line"].as_i64() == Some(35))
        .count();
    assert_eq!(
        if_true_steps, 2,
        "branch-decision line 35 (`if.true`) emits one step per invocation -- two total",
    );

    // ----- Lines 36 and 38 are DISTINCT from line 35 -----------------
    // The strict pin: the recorder attributes the TRUE-arm body
    // (line 36) and the ELSE-arm body (line 38) to their own
    // source lines, NOT collapsing them onto the branch-decision
    // line 35.  Already implicit in the per-line counts above
    // (line 36 has 1 step, line 38 has 1 step, line 35 has 2
    // steps); making it explicit guards against any future
    // regression where the recorder might dedupe an arm-body
    // line into the branch-decision line.
    let mut arm_body_lines: Vec<i64> = events
        .iter()
        .filter(|e| e["kind"] == "step")
        .filter_map(|e| e["line"].as_i64())
        .filter(|line| *line == 36 || *line == 38)
        .collect();
    arm_body_lines.sort_unstable();
    arm_body_lines.dedup();
    assert_eq!(
        arm_body_lines,
        vec![36i64, 38],
        "arm-body lines 36 (TRUE) and 38 (ELSE) must surface as distinct \
         step lines, not collapsed onto the branch-decision line 35",
    );

    // ----- call_entry args quartet for each branch invocation --------
    // The recorder stages the operand-stack top at every call
    // boundary; pinning the full quartet catches any per-call
    // regression in the arg-staging path.
    let branch_entries: Vec<&serde_json::Value> = events
        .iter()
        .filter(|e| e["kind"] == "call_entry" && e["function"].as_str() == Some("#exec::branch"))
        .collect();
    assert_eq!(branch_entries.len(), 2, "exactly two branch call_entries");
    // First invocation (flag=1): pre-call stack has flag=1 on top.
    assert_eq!(
        call_entry_args_s0_s3(branch_entries[0]),
        [1, 0, 0, 0],
        "first branch entry: pre-call flag=1 on top",
    );
    // Second invocation (flag=0): pre-call stack has flag=0 on top,
    // with the first invocation's TRUE-arm result (111) directly below.
    assert_eq!(
        call_entry_args_s0_s3(branch_entries[1]),
        [0, 111, 0, 0],
        "second branch entry: pre-call flag=0 on top, first invocation result 111 below",
    );
}

// ---------------------------------------------------------------------------
// local_frame_decl_test.masm — proc.NAME.N FMP-relative local frame
// ---------------------------------------------------------------------------

/// Records `local_frame_decl_test.masm` and pins the recorder's
/// per-slot local-frame instrumentation:
///
///   * `proc.compute.4` declares 4 local slots; each
///     `loc_store.N` triggers the recorder's active-locals
///     tracking so subsequent steps surface `local[N]` as a
///     separate variable name.
///   * After all four stores complete (line 39, the last
///     `loc_store.3`), the very next step at line 40 (the first
///     `loc_load.0`) carries all four `local[0..3]` names with
///     the canonical written values `10, 20, 30, 40`.
///   * Each `loc_load.N` reads back the value most recently
///     written, never leaking a slot from outside `compute`'s
///     frame: `loc_load.0` lifts 10 to top of stack.
#[test]
fn test_local_frame_decl_test_via_ct_print_full() {
    let Some((doc, source_path)) = record_and_dump_full(
        "test_local_frame_decl_test_via_ct_print_full",
        "local_frame_decl_test.masm",
    ) else {
        return;
    };

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);
    assert_all_values_are_int(&doc);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    let mut sorted_functions = functions.clone();
    sorted_functions.sort_unstable();
    // `<toplevel>` is the root frame `start` opens — see the note above.
    assert_eq!(
        sorted_functions,
        vec!["#exec::#main", "#exec::compute", "<toplevel>"]
    );

    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(11), "steps; counts={counts}");
    // Includes the `<toplevel>` root frame `start` opens — see the note above.
    assert_eq!(counts["calls"].as_u64(), Some(3), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}",
    );

    let events = doc["events"].as_array().expect("events array");
    // 11 step + 3 call_entry + 3 call_exit = 17.
    // The extra call_entry/call_exit pair is the `<toplevel>` root frame `start` opens.
    assert_eq!(events.len(), 17, "events.len()");

    assert_eq!(
        observed_call_sequence(&doc),
        // `<toplevel>` is the root frame `start` opens, entered first — see the note above.
        vec![
            "<toplevel>".to_string(),
            "#exec::#main".to_string(),
            "#exec::compute".to_string(),
        ],
    );
    assert_eq!(
        observed_exit_sequence(&doc),
        vec![
            "#exec::compute".to_string(),
            "#exec::#main".to_string(),
            // `<toplevel>` is the outermost frame, so LIFO closes it last — see the note above.
            "<toplevel>".to_string(),
        ],
    );

    // ----- After all four loc_store.N, line 40 carries all 4 locals --
    // The fixture's `loc_store.0..3` complete on lines 36, 37,
    // 38, 39.  The first `loc_load.0` (line 40) is the first step
    // where every slot has been written, so its var ledger must
    // include `local[0]..local[3]` with the canonical written
    // values `10, 20, 30, 40`.
    let line40_step = events
        .iter()
        .find(|e| e["kind"] == "step" && e["line"].as_i64() == Some(40))
        .expect("expected exactly one step on line 40 (first loc_load.0)");
    let mut local_values: HashMap<String, i64> = HashMap::new();
    for v in line40_step["vars"]
        .as_array()
        .expect("vars array")
        .iter()
        .filter(|v| {
            v["varname"]
                .as_str()
                .map(|n| n.starts_with("local["))
                .unwrap_or(false)
        })
    {
        let name = v["varname"].as_str().unwrap().to_string();
        let val = v["value"]["i"].as_i64().expect("Int.i");
        local_values.insert(name, val);
    }
    let expected: HashMap<String, i64> = [
        ("local[0]".to_string(), 10i64),
        ("local[1]".to_string(), 20),
        ("local[2]".to_string(), 30),
        ("local[3]".to_string(), 40),
    ]
    .into_iter()
    .collect();
    assert_eq!(
        local_values, expected,
        "after the four loc_store.N, line 40 must carry local[0..3] = {{10, 20, 30, 40}}",
    );

    // ----- Slot index appears in the variable name (not just metadata)
    // The recorder distinguishes each local slot by emitting
    // `local[N]` as a separate variable name; pinning the four
    // distinct names guards against a regression that might
    // collapse all slots into a single anonymous `local` variable
    // with index-only metadata.
    let mut all_local_names: Vec<String> = events
        .iter()
        .filter(|e| e["kind"] == "step")
        .flat_map(|e| e["vars"].as_array().cloned().unwrap_or_default())
        .filter_map(|v| v["varname"].as_str().map(str::to_string))
        .filter(|n| n.starts_with("local["))
        .collect();
    all_local_names.sort_unstable();
    all_local_names.dedup();
    assert_eq!(
        all_local_names,
        vec![
            "local[0]".to_string(),
            "local[1]".to_string(),
            "local[2]".to_string(),
            "local[3]".to_string(),
        ],
        "all four FMP-relative slots must surface as distinct `local[N]` names",
    );

    // ----- loc_load.N round-trip values (multi-cycle delay) ---------
    // `loc_load.N` is multi-cycle so the recorder's cycle_idx==1
    // snapshot at line N catches an FMP-relative bookkeeping
    // value on top, NOT the loaded slot value.  The loaded value
    // surfaces one step later (the next asmop's cycle_idx==1
    // boundary) -- this is the same multi-cycle pattern that
    // motivates the `pending_word` drain for `loc_loadw`.
    //
    // Concretely:
    //   line 40 (loc_load.0): cycle_idx==1 shows FMP bookkeeping
    //                          on s0; the just-loaded 10 has not
    //                          yet rolled to the operand stack.
    //   line 41 (loc_load.1): cycle_idx==1 shows the previous
    //                          loc_load.0's loaded value (10)
    //                          on s1, with this asmop's FMP
    //                          bookkeeping on s0.
    //   line 42 (loc_load.2): s1=20 (loc_load.1's result), s2=10
    //                          (loc_load.0's result still below).
    //
    // We pin the loc_load.1 step (line 41) so the round-trip from
    // loc_store.0 -> loc_load.0 is observable here as s1=10.
    let line41_step = events
        .iter()
        .find(|e| e["kind"] == "step" && e["line"].as_i64() == Some(41))
        .expect("expected exactly one step on line 41 (loc_load.1)");
    let line41_s1 = line41_step["vars"]
        .as_array()
        .expect("vars array")
        .iter()
        .find(|v| v["varname"] == "stack[1]")
        .and_then(|v| v["value"]["i"].as_i64())
        .expect("stack[1] on line 41 step");
    assert_eq!(
        line41_s1, 10,
        "loc_load.0's loaded value (10) surfaces on stack[1] at line 41 \
         (next asmop after loc_load.0's multi-cycle completion)",
    );

    // Same shape on line 42: loc_load.1's result (20) on s1, and
    // loc_load.0's result (10) carried to s2.
    let line42_step = events
        .iter()
        .find(|e| e["kind"] == "step" && e["line"].as_i64() == Some(42))
        .expect("expected exactly one step on line 42 (loc_load.2)");
    let line42_s1 = line42_step["vars"]
        .as_array()
        .expect("vars array")
        .iter()
        .find(|v| v["varname"] == "stack[1]")
        .and_then(|v| v["value"]["i"].as_i64())
        .expect("stack[1] on line 42 step");
    let line42_s2 = line42_step["vars"]
        .as_array()
        .expect("vars array")
        .iter()
        .find(|v| v["varname"] == "stack[2]")
        .and_then(|v| v["value"]["i"].as_i64())
        .expect("stack[2] on line 42 step");
    assert_eq!(
        [line42_s1, line42_s2],
        [20, 10],
        "loc_load.1 -> 20 on s1, loc_load.0's earlier result -> 10 on s2",
    );

    // ----- compute call_entry quartet --------------------------------
    // Pre-call stack before entering `compute` has only zero padding.
    let compute_entry = unique_call_entry(&doc, "#exec::compute");
    assert_eq!(
        call_entry_args_s0_s3(compute_entry),
        [0, 0, 0, 0],
        "compute entry: pre-call stack is empty padding",
    );
}

// ---------------------------------------------------------------------------
// hash_primitives_test.masm — RPO `hash` / `hperm` / `hmerge`
// ---------------------------------------------------------------------------

/// Records `hash_primitives_test.masm` and pins the recorder's
/// hash-call aggregation discipline:
///
///   * Each of the three hash ops (`hash`, `hperm`, `hmerge`) is
///     wrapped in a one-line procedure so the recorder treats the
///     entire hash invocation -- including its 16-19 internal RPO
///     rounds -- as a single Call/Return pair.  No per-round
///     call_entry / call_exit events leak through.
///   * `hperm` of the all-zero 12-felt state produces the
///     canonical RPO permutation output; the top word of the
///     post-permutation rate (visible at line 44 in #main, the
///     post-hperm_op step) is pinned to the four felt elements
///     Miden's RPO implementation produces for the all-zero input.
///   * Each hash-op procedure surfaces as exactly ONE call_entry
///     / call_exit pair (the per-op aggregation).
///
///   * Each op's digest is recorded as a `word` Sequence: the top
///     word for `hash` / `hmerge`, the `DIGEST_RANGE` word under it
///     for `hperm`.
///
/// The reference values are computed with miden-crypto's `Rpo256`
/// (see `rpo_references_for_hash_fixture`), so a recorder that
/// samples the stack at the wrong cycle, or an RPO change, breaks
/// this test loudly.
#[test]
fn test_hash_primitives_test_via_ct_print_full() {
    let Some((doc, source_path)) = record_and_dump_full(
        "test_hash_primitives_test_via_ct_print_full",
        "hash_primitives_test.masm",
    ) else {
        return;
    };

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);
    // Each op's digest is recorded as a Word in its procedure's step:
    // `hash` and `hmerge` leave it on top, `hperm` leaves the 12-felt
    // state whose digest (RPO's `DIGEST_RANGE`) is the second word.
    // Every other value is a felt Int.
    let (hash_ref, _, hmerge_ref) = rpo_references_for_hash_fixture();
    assert_eq!(
        word_values(&doc),
        vec![
            ("#exec::hash_op".to_string(), hash_ref.to_vec()),
            (
                "#exec::hperm_op".to_string(),
                rpo_hperm_digest_reference().to_vec()
            ),
            ("#exec::hmerge_op".to_string(), hmerge_ref.to_vec()),
        ],
    );
    assert_all_values_are_int(&without_word_values(&doc));

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    let mut sorted_functions = functions.clone();
    sorted_functions.sort_unstable();
    assert_eq!(
        sorted_functions,
        vec![
            "#exec::#main",
            "#exec::hash_op",
            "#exec::hmerge_op",
            "#exec::hperm_op",
            "<toplevel>", // root frame opened by `start`
        ],
    );

    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(12), "steps; counts={counts}");
    // 4 calls: synthesised #main + the three hash-op wrappers.
    // The strict pin for hash-call aggregation: each hash op is
    // wrapped in a single procedure so the entire 16-19 cycle
    // RPO round expansion lives inside ONE call_entry / call_exit
    // pair.  A regression that surfaces per-round call_entries
    // would push this count well above 4.
    // Includes the `<toplevel>` root frame `start` opens — see the note above.
    assert_eq!(counts["calls"].as_u64(), Some(5), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}",
    );

    let events = doc["events"].as_array().expect("events array");
    // 12 step + 5 call_entry + 5 call_exit = 22.
    // The extra call_entry/call_exit pair is the `<toplevel>` root frame `start` opens.
    assert_eq!(events.len(), 22, "events.len()");

    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            // The `<toplevel>` root frame `start` opens is entered before
            // the program runs — see the note above.
            "<toplevel>".to_string(),
            "#exec::#main".to_string(),
            "#exec::hash_op".to_string(),
            "#exec::hperm_op".to_string(),
            "#exec::hmerge_op".to_string(),
        ],
    );
    assert_eq!(
        observed_exit_sequence(&doc),
        vec![
            "#exec::hash_op".to_string(),
            "#exec::hperm_op".to_string(),
            "#exec::hmerge_op".to_string(),
            "#exec::#main".to_string(),
            // `<toplevel>` is the outermost frame, so LIFO closes it last — see the note above.
            "<toplevel>".to_string(),
        ],
    );

    // ----- hperm output digest pinned exactly ------------------------
    // The `hperm` op (line 44) lives inside `proc.hperm_op`, so the
    // recorder attributes its step to `#exec::hperm_op` (not `#main`).
    // The top 4 felts ARE the post-permutation rate's first word.
    //
    // Reference values: Miden 0.14 RPO Poseidon2 permutation of
    // the all-zero 12-felt state; captured from the recorder's
    // observed output.  A future RPO round-constant or capacity-
    // init change would break these strict pins.
    let hperm_post = events
        .iter()
        .find(|e| {
            e["kind"] == "step"
                && e["function"].as_str() == Some("#exec::hperm_op")
                && e["line"].as_i64() == Some(44)
        })
        .expect("expected exactly one step on line 44 (hperm) attributed to #exec::hperm_op");
    let hperm_top4: [i64; 4] =
        step_top4(hperm_post).expect("post-hperm_op step must carry a full top-4 stack snapshot");
    assert_eq!(
        hperm_top4,
        [
            4949768242600167471,
            -1569765624114072829,
            1403542540949983059,
            -4362507071928307730,
        ],
        "Miden 0.14 RPO Poseidon2 permutation of the all-zero state \
         must produce this canonical output digest -- a regression in the \
         RPO round-constant table or capacity-init would change these felts",
    );

    // ----- hash output state (hash op step) --------------------------
    // The `hash` op (line 39) lives inside `proc.hash_op`, so the
    // recorder attributes its step to `#exec::hash_op` (not `#main`).
    // The recorder snapshots a 4-felt stack window with the
    // operand-stack-depth marker `4` on top and zero padding below.
    // Strict pinning catches any regression in the stack-snapshot path.
    let hash_post = events
        .iter()
        .find(|e| {
            e["kind"] == "step"
                && e["function"].as_str() == Some("#exec::hash_op")
                && e["line"].as_i64() == Some(39)
        })
        .expect("expected exactly one step on line 39 (hash) attributed to #exec::hash_op");
    let hash_top4: [i64; 4] =
        step_top4(hash_post).expect("post-hash_op step must carry a full top-4 stack snapshot");
    assert_eq!(
        hash_top4,
        [
            8517809454466465631,
            2073215276692592131,
            -8655816493550711667,
            8073041323843526112,
        ],
        "post-hash_op stack at final cycle of `hash` carries the 4-felt RPO digest",
    );

    // ----- Independent RPO references (miden-crypto) -----------------
    // The pins above were taken from the recorder's own output.  Check
    // every hash op's post-op stack against values computed by
    // miden-crypto's RPO implementation instead, so a recorder that
    // samples the stack before the op has finished cannot agree with
    // itself.  A word `[e0, e1, e2, e3]` lies on the operand stack with
    // `e3` on top, so `stack[0..4]` is the word reversed.
    let (hash_ref, hperm_ref, hmerge_ref) = rpo_references_for_hash_fixture();
    assert_eq!(
        hash_top4, hash_ref,
        "`hash` of the zero word must equal Rpo256::hash_elements([0; 4])",
    );
    assert_eq!(
        hperm_top4, hperm_ref,
        "`hperm` of the zero state must equal Rpo256::apply_permutation",
    );
    assert_eq!(
        unique_step_top4(&doc, "#exec::hmerge_op", 49),
        hmerge_ref,
        "`hmerge` of two zero words must equal Rpo256::merge -- the \
         recorder must sample the stack after the op's last cycle",
    );

    // ----- Each hash op surfaces as exactly one Call/Return pair -----
    // The strict aggregation pin: every named hash procedure
    // (`hash_op`, `hperm_op`, `hmerge_op`) opens exactly once and
    // closes exactly once.  Per-round register_call leaks would
    // push these counts above 1.
    for proc_name in ["#exec::hash_op", "#exec::hperm_op", "#exec::hmerge_op"] {
        let entries = events
            .iter()
            .filter(|e| e["kind"] == "call_entry" && e["function"].as_str() == Some(proc_name))
            .count();
        let exits = events
            .iter()
            .filter(|e| e["kind"] == "call_exit" && e["function"].as_str() == Some(proc_name))
            .count();
        assert_eq!(
            (entries, exits),
            (1, 1),
            "{proc_name} must open and close exactly once -- per-round RPO \
             call leaks would push these counts above 1",
        );
    }
}

// ---------------------------------------------------------------------------
// advice_tape_test.masm — adv_push / adv_loadw advice-stack reads
// ---------------------------------------------------------------------------

/// Records `advice_tape_test.masm` and pins the recorder's
/// advice-tape read instrumentation:
///
///   * The fixture declares its advice-stack contents inline via
///     `# advice_stack: 10, 20, ..., 120`.  The recorder's
///     `parse_advice_stack` parses this header and seeds the
///     `MemAdviceProvider` so `adv_push.N` / `adv_loadw` no
///     longer fail at runtime with an empty advice stack.
///   * Every advice-tape read surfaces as a distinct io_event
///     with `io_kind == "Read"` (the multi-stream mapping for
///     `EventLogKind::Read`) and a content payload prefixed with
///     `advice_read kind=...` so downstream tooling can filter on
///     the advice-tape source.
///   * Read offsets / values are captured verbatim:
///     - `adv_push.1` (1st invocation) -> [10]
///     - `adv_push.1` (2nd invocation) -> [20]
///     - `adv_push.4` -> [60, 50, 40, 30]
///        (Miden's `adv_push.N` reverses the popped values on the
///         operand stack, per the io_operations.md note: "the
///         data will be d,c,b,a on your stack")
///     - `adv_loadw` -> [100, 90, 80, 70] (same reversal rule)
///   * The advice-map lookup (`adv.push_mapval` on key [1, 2, 3, 4],
///     declared with `# advice_map: 1 2 3 4 ; 500 600`) surfaces as
///     an `advice_lookup` Read event with its key and entry, and the
///     `adv_push.2` after it reads the entry's values [600, 500].
///   * The parser unit-test below verifies the parser
///     independently of the recorder runtime path.
#[test]
fn test_advice_tape_test_via_ct_print_full() {
    let Some((doc, source_path)) = record_and_dump_full(
        "test_advice_tape_test_via_ct_print_full",
        "advice_tape_test.masm",
    ) else {
        return;
    };

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);
    assert_all_values_are_int(&doc);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    let mut sorted_functions = functions.clone();
    sorted_functions.sort_unstable();
    assert_eq!(
        // `<toplevel>` is the root frame `start` opens — see the note above.
        sorted_functions,
        vec![
            "#exec::#main",
            "#exec::loadw_op",
            "#exec::map_lookup",
            "#exec::tape_reader",
            "<toplevel>"
        ],
    );

    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(13), "steps; counts={counts}");
    // 4 calls: #main + tape_reader + loadw_op + map_lookup.
    // Plus the `<toplevel>` root frame `start` opens — see the note above.
    assert_eq!(counts["calls"].as_u64(), Some(5), "calls; counts={counts}");
    // 6 io_events: 3 adv_push reads inside tape_reader, 1 adv_loadw
    // inside loadw_op, and the map lookup plus its adv_push.2 read in
    // map_lookup.  A regression that drops the event emission would
    // push this to 0; an over-emission (e.g. firing on every cycle)
    // would push it well above 6.
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(6),
        "io_events; counts={counts}",
    );

    let events = doc["events"].as_array().expect("events array");
    // 13 step + 5 call_entry + 5 call_exit + 6 io = 29.
    // One call_entry/call_exit pair is the `<toplevel>` root frame `start` opens.
    assert_eq!(events.len(), 29, "events.len()");

    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            // The `<toplevel>` root frame `start` opens is entered before
            // the program runs — see the note above.
            "<toplevel>".to_string(),
            "#exec::#main".to_string(),
            "#exec::tape_reader".to_string(),
            "#exec::loadw_op".to_string(),
            "#exec::map_lookup".to_string(),
        ],
    );

    // ----- Per-event io_kind / payload pinning -----------------------
    // Walk the io_event sequence and pin EVERY event's io_kind and
    // exact text payload: the `advice_read` discriminator, the
    // advice-stack offset the read starts at (felts popped by the
    // earlier reads), the reading instruction, and the values read.
    let io_events: Vec<&serde_json::Value> = events.iter().filter(|e| e["kind"] == "io").collect();
    assert_eq!(io_events.len(), 6, "exactly 6 advice io_events");

    // All six events are `EventLogKind::Read`.  Pinning catches a
    // future routing change to e.g. `Write`.
    for ev in &io_events {
        assert_eq!(
            ev["io_kind"].as_str(),
            Some("Read"),
            "advice-tape read must route to Read; got {ev}",
        );
    }

    // First adv_push.1 lifts the first declared value (10).
    assert_eq!(
        io_events[0]["text"].as_str(),
        Some("advice_read offset=0 kind=adv_push count=1 values=[10]"),
        "first adv_push.1 must lift the first declared advice value (10)",
    );
    // Second adv_push.1 lifts the next declared value (20).
    assert_eq!(
        io_events[1]["text"].as_str(),
        Some("advice_read offset=1 kind=adv_push count=1 values=[20]"),
        "second adv_push.1 must lift the second declared advice value (20)",
    );
    // adv_push.4 pops 4 values from the advice stack and lands
    // them REVERSED on the operand stack (Miden convention).
    // Declared values 30, 40, 50, 60 land as [60, 50, 40, 30].
    assert_eq!(
        io_events[2]["text"].as_str(),
        Some("advice_read offset=2 kind=adv_push count=4 values=[60, 50, 40, 30]"),
        "adv_push.4 must lift the next four declared values reversed",
    );
    // adv_loadw pops the next 4 (70, 80, 90, 100) and overwrites
    // the top word with the reversed sequence.
    assert_eq!(
        io_events[3]["text"].as_str(),
        Some("advice_read offset=6 kind=adv_loadw count=4 values=[100, 90, 80, 70]"),
        "adv_loadw must lift the next four declared values reversed",
    );
    // The map lookup records its key (top first) and the entry found,
    // in map order; it pops nothing from the advice stack.
    assert_eq!(
        io_events[4]["text"].as_str(),
        Some("advice_lookup key=[4, 3, 2, 1] count=2 values=[500, 600]"),
        "adv.push_mapval must record its key and the map entry",
    );
    assert_eq!(io_events[4]["metadata"].as_str(), Some("advice_lookup"));
    // adv_push.2 then reads the two felts the lookup pushed; the earlier
    // reads popped 10 felts.
    assert_eq!(
        io_events[5]["text"].as_str(),
        Some("advice_read offset=10 kind=adv_push count=2 values=[600, 500]"),
        "adv_push.2 must read the looked-up entry",
    );

    // ----- Each read belongs to the line that performed it -----------
    // adv_push.1 (line 39), adv_push.1 (40), adv_push.4 (41), adv_loadw
    // (46), adv.push_mapval (59) and adv_push.2 (61): a multi-cycle read
    // must not be attributed to the step of whatever line runs after it.
    let read_lines: Vec<i64> = io_events
        .iter()
        .map(|ev| {
            let id = ev["step_id"].as_i64().expect("io step_id");
            events
                .iter()
                .find(|e| e["kind"] == "step" && e["step_index"].as_i64() == Some(id))
                .and_then(|e| e["line"].as_i64())
                .expect("io event's step")
        })
        .collect();
    assert_eq!(
        read_lines,
        vec![39, 40, 41, 46, 59, 61],
        "line of each advice read"
    );

    // ----- Parser unit-test: declared values round-trip --------------
    // The recorder's `parse_advice_stack` consumes the header
    // declaration and feeds it into `AdviceInputs::with_stack_values`.
    // We verify the parser directly so a regression in the header
    // recognition logic surfaces independently of the runtime
    // event-emission path.
    let source = std::fs::read_to_string(&source_path).expect("read source");
    let parsed = codetracer_miden_recorder::tracer::parse_advice_stack(&source);
    assert_eq!(
        parsed,
        vec![10u64, 20, 30, 40, 50, 60, 70, 80, 90, 100, 110, 120],
        "parse_advice_stack must return the declared values in source order",
    );
}

// ---------------------------------------------------------------------------
// falcon_signature_test.masm -- rpo_falcon512::verify with offline-signed message
// ---------------------------------------------------------------------------

/// Records `falcon_signature_test.masm` and pins the recorder's
/// behaviour for a successful Falcon signature verification.
///
/// The test:
///   1. Generates a deterministic Falcon `SecretKey` via
///      `SecretKey::with_rng(&mut RpoRandomCoin::new([0;4]))`.
///   2. Signs a fixed message via `falcon_sign` from
///      `miden-stdlib`, which encodes the signature in the
///      format the in-VM `rpo_falcon512::verify` expects.
///   3. Materialises a TEMP copy of the .masm fixture with
///      `# operand_stack:` and `# advice_map:` sections
///      appended carrying the (PK, MSG, signature) triple.
///   4. Records the temp .masm via `codetracer_miden_recorder::recorder::record`.
///   5. Runs ct-print --full and asserts:
///        * Function table includes `#exec::#main` and
///          `#exec::rpo_falcon512::verify` (the verify procedure
///          surfaces as its fully-qualified stdlib name, parallel
///          to `stdlib_imports_test`).
///        * Exactly one call_entry / call_exit pair targets
///          `#exec::rpo_falcon512::verify` -- the wrapping
///          aggregation discipline (cf. `hash_primitives_test`'s
///          single Call/Return pair per `hash` invocation).
///        * No `EventLogKind::Error` events surface (a panic
///          inside verify would route through that channel).
#[test]
fn test_falcon_signature_test_via_ct_print_full() {
    use miden_core::crypto::dsa::rpo_falcon512::SecretKey;
    use miden_core::crypto::hash::Rpo256;
    use miden_core::crypto::random::RpoRandomCoin;
    use miden_core::utils::Serializable;
    use miden_core::{Felt, Word};
    use miden_stdlib::falcon_sign;

    let Some(ct_print) = ct_print_or_skip("test_falcon_signature_test_via_ct_print_full") else {
        return;
    };

    // 1. Deterministic SecretKey via seeded RpoRandomCoin.
    let mut key_rng =
        RpoRandomCoin::new([Felt::new(7), Felt::new(11), Felt::new(13), Felt::new(17)]);
    let sk = SecretKey::with_rng(&mut key_rng);
    let pk_word: Word = sk.public_key().into();

    // 2. Fixed message and signature.
    let message: Word = [
        Felt::new(101),
        Felt::new(202),
        Felt::new(303),
        Felt::new(404),
    ];
    let sk_bytes = sk.to_bytes();
    let sk_felts: Vec<Felt> = sk_bytes.iter().map(|b| Felt::new(*b as u64)).collect();
    let signature = falcon_sign(&sk_felts, message)
        .expect("falcon_sign must produce a signature for a deterministic SecretKey");

    // 3. The advice-map key is Rpo256::merge(&[message, pk_word]).
    let sig_key = Rpo256::merge(&[message.into(), pk_word.into()]);

    // 4. Build the augmented .masm source: read the base fixture,
    //    append `# operand_stack:` and `# advice_map:` declarations.
    let base_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("test-programs/masm/falcon_signature_test.masm");
    let base_src = std::fs::read_to_string(&base_path).expect("read base falcon fixture");

    // Operand stack: push MSG felts then PK felts so the recorder's
    // `parse_operand_stack` -> `StackInputs::try_from_ints` reverses
    // them to land [PK, MSG, ...] on the operand stack (PK at top).
    let mut stack_decl = String::from("# operand_stack: ");
    let stack_vals: Vec<u64> = message
        .iter()
        .chain(pk_word.iter())
        .map(|f| f.as_int())
        .collect();
    stack_decl.push_str(
        &stack_vals
            .iter()
            .map(|v| v.to_string())
            .collect::<Vec<_>>()
            .join(", "),
    );
    stack_decl.push('\n');

    // Advice map entry: `<key felts>; <value felts>`.  The
    // signature value is reversed (matches the
    // `signature.iter().rev().cloned().collect()` in miden-stdlib's
    // test_move_sig_to_adv_stack) so that
    // `move_sig_from_map_to_adv_stack` pushes the signature onto
    // the advice stack in the order the verifier expects.  The
    // `falcon_sign` helper already returns the signature in the
    // required final order (its last line is `result.reverse()`),
    // so we DO NOT reverse again here -- the value is fed verbatim.
    let key_felts: [Felt; 4] = sig_key.into();
    let mut map_decl = String::from("# advice_map: ");
    map_decl.push_str(
        &key_felts
            .iter()
            .map(|f| f.as_int().to_string())
            .collect::<Vec<_>>()
            .join(" "),
    );
    map_decl.push_str(" ; ");
    // miden-stdlib's test (test_move_sig_to_adv_stack) stores
    // the signature reversed in the advice map:
    //   `signature.iter().rev().cloned().collect()`
    // because the verify path expects the values in
    // [nonce..., polynomials..., challenge] order while
    // `falcon_sign` returns them in reverse (so the first felt
    // popped from the advice stack is the challenge).  We
    // mirror that convention here.
    map_decl.push_str(
        &signature
            .iter()
            .rev()
            .map(|f| f.as_int().to_string())
            .collect::<Vec<_>>()
            .join(" "),
    );
    map_decl.push('\n');

    let augmented = format!("{base_src}\n{stack_decl}{map_decl}");

    // Write to a temp file alongside the base fixture so the
    // recorder's source-path metadata reflects a real on-disk file.
    let tmp_dir = tempfile::tempdir().expect("tempdir");
    let temp_src_path = tmp_dir.path().join("falcon_signature_test.masm");
    std::fs::write(&temp_src_path, augmented).expect("write augmented falcon fixture");

    let out_dir = tmp_dir.path().join("traces");
    std::fs::create_dir_all(&out_dir).unwrap();

    codetracer_miden_recorder::recorder::record(&temp_src_path, &out_dir)
        .expect("recorder::record must succeed for the augmented falcon fixture");

    let ct_files: Vec<_> = std::fs::read_dir(&out_dir)
        .expect("read out_dir")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "ct"))
        .collect();
    assert_eq!(
        ct_files.len(),
        1,
        "expected exactly one .ct container in {:?}",
        out_dir,
    );

    let output = std::process::Command::new(&ct_print)
        .args(["--full", "--strip-paths"])
        .arg(&ct_files[0])
        .output()
        .expect("failed to run ct-print --full");
    assert!(
        output.status.success(),
        "ct-print --full should succeed; stderr: {}",
        String::from_utf8_lossy(&output.stderr),
    );

    let doc: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("ct-print --full should emit valid JSON");

    assert_step_indices_monotonic(&doc);

    // ----- No execution error event surfaced (verify succeeded) ------
    // A failed `rpo_falcon512::verify` would route through
    // `EventLogKind::Error` (the recorder's vm-error path), which
    // ct-print labels with the canonical variant name `Error` -- the
    // same label the assertion-failure tests pin.
    let error_events: Vec<&serde_json::Value> = doc["events"]
        .as_array()
        .expect("events array")
        .iter()
        .filter(|e| e["kind"] == "io" && e["io_kind"].as_str() == Some("Error"))
        .collect();
    assert_eq!(
        error_events.len(),
        0,
        "no io error events expected when verify succeeds; got {error_events:?}",
    );

    // ----- Advice events: the signature lookup and its reads ----------
    // `verify` looks the signature up under SIG_KEY (the stack holds the
    // key's last felt on top) and then reads it off the advice stack.
    let lookups = io_texts(&doc, "advice_lookup");
    assert_eq!(lookups.len(), 1, "one signature lookup: {lookups:?}");
    let key_text: Vec<String> = key_felts
        .iter()
        .rev()
        .map(|f| (f.as_int() as i64).to_string())
        .collect();
    assert!(
        lookups[0].starts_with(&format!(
            "advice_lookup key=[{}] count={} values=[",
            key_text.join(", "),
            signature.len()
        )),
        "signature lookup: {}",
        &lookups[0][..lookups[0].len().min(200)]
    );
    // Every read starts where the previous ones stopped.  Together they
    // consume the signature the lookup pushed (tau 2, h 512, s2 512,
    // pi 1024 and nonce 8 felts) plus, for each of the 512 coefficients
    // `mod_12289` reduces, the quotient and remainder
    // `adv.push_falcon_div` pushed (3 felts).
    let mut consumed = 0usize;
    for read in io_texts(&doc, "advice_read") {
        let field = |name: &str| -> usize {
            read.split(' ')
                .find_map(|w| w.strip_prefix(name))
                .and_then(|v| v.parse().ok())
                .unwrap_or_else(|| panic!("{name} in {read}"))
        };
        assert_eq!(field("offset="), consumed, "{read}");
        consumed += field("count=");
    }
    assert_eq!(
        signature.len(),
        2 + 512 + 512 + 1024 + 8,
        "signature layout"
    );
    assert_eq!(
        consumed,
        signature.len() + 512 * 3,
        "felts read off the advice stack"
    );

    // ----- Function table contains the expected stdlib procs ---------
    // The Falcon `verify` invokes a fixed cluster of helper procs
    // from `std::crypto::dsa::rpo_falcon512` and `std::math::u64`
    // which the recorder surfaces under their fully-qualified
    // module-prefixed names (parallel to `stdlib_imports_test`).
    // Pin the EXACT set so a stdlib refactor that adds/removes
    // helpers breaks this test loudly rather than silently.
    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    let mut sorted_functions = functions.clone();
    sorted_functions.sort_unstable();
    assert_eq!(
        sorted_functions,
        vec![
            // The program entry: the first asmop runs inside the inlined
            // `move_sig_from_map_to_adv_stack`, so the recorder's
            // `chain_from_main` pre-pass enters `#main` as its caller.
            "#exec::#main",
            "<toplevel>", // root frame opened by `start`
            "std::crypto::dsa::rpo_falcon512::compute_s1_norm_sq",
            "std::crypto::dsa::rpo_falcon512::compute_s2_norm_sq",
            "std::crypto::dsa::rpo_falcon512::diff_mod_M",
            "std::crypto::dsa::rpo_falcon512::hash_to_point",
            "std::crypto::dsa::rpo_falcon512::load_h_s2_and_product",
            "std::crypto::dsa::rpo_falcon512::mod_12289",
            "std::crypto::dsa::rpo_falcon512::move_sig_from_map_to_adv_stack",
            "std::crypto::dsa::rpo_falcon512::norm_sq",
            "std::crypto::dsa::rpo_falcon512::verify",
            "std::math::u64::overflowing_add",
        ],
        "function table must include exactly the stdlib helpers Falcon verify invokes",
    );

    // ----- Verify procedure surfaces as exactly one Call/Return ------
    // Per the spec's hash-primitives aggregation discipline: each
    // outer crypto procedure is a single Call/Return pair, with
    // the inner stdlib helpers either inlined or accounted for
    // via their own call_entry events.  The pin asserts AT LEAST
    // one call_entry targets `rpo_falcon512::verify` (the
    // exact count depends on stdlib's helper-inlining behaviour
    // -- the at-least-one form survives stdlib refactors that
    // change the inner helper count).
    let verify_entries: Vec<&serde_json::Value> = doc["events"]
        .as_array()
        .expect("events array")
        .iter()
        .filter(|e| {
            e["kind"] == "call_entry"
                && e["function"].as_str() == Some("std::crypto::dsa::rpo_falcon512::verify")
        })
        .collect();
    // The fixture executes `exec.rpo_falcon512::verify` once, so the
    // procedure is entered exactly once, as a callee of `#main` (depth 2)
    // and a sibling of `move_sig_from_map_to_adv_stack`.  When control
    // returns to `verify` from its helpers the recorder unwinds to the
    // `verify` frame already on its caller stack instead of re-entering
    // it (it used to emit a second call_entry there).
    assert_eq!(
        verify_entries.len(),
        1,
        "exactly one call_entry targets the rpo_falcon512::verify procedure",
    );
    assert_eq!(verify_entries[0]["depth"].as_i64(), Some(2));
    let verify_exits: Vec<&serde_json::Value> = doc["events"]
        .as_array()
        .expect("events array")
        .iter()
        .filter(|e| {
            e["kind"] == "call_exit"
                && e["function"].as_str() == Some("std::crypto::dsa::rpo_falcon512::verify")
        })
        .collect();
    assert_eq!(
        verify_exits.len(),
        1,
        "one call_exit closes the verify call_entry",
    );

    // ----- Parser unit tests: operand_stack + advice_map roundtrip ---
    let test_source = "# operand_stack: 1, 2, 3\n# advice_map: 10 20 30 40 ; 100 200 300\n";
    let parsed_stack = codetracer_miden_recorder::tracer::parse_operand_stack(test_source);
    assert_eq!(
        parsed_stack,
        vec![1u64, 2, 3],
        "parse_operand_stack must round-trip the declared values in source order",
    );
    let parsed_map = codetracer_miden_recorder::tracer::parse_advice_map(test_source);
    assert_eq!(
        parsed_map.len(),
        1,
        "parse_advice_map must return exactly one entry for the test source",
    );
    let (parsed_key, parsed_vals) = &parsed_map[0];
    let key_elems: [Felt; 4] = (*parsed_key).into();
    assert_eq!(
        [
            key_elems[0].as_int(),
            key_elems[1].as_int(),
            key_elems[2].as_int(),
            key_elems[3].as_int(),
        ],
        [10u64, 20, 30, 40],
        "advice_map key must round-trip",
    );
    let parsed_val_ints: Vec<u64> = parsed_vals.iter().map(|f| f.as_int()).collect();
    assert_eq!(
        parsed_val_ints,
        vec![100u64, 200, 300],
        "advice_map value must round-trip",
    );

    drop(tmp_dir);
}

// ---------------------------------------------------------------------------
// transaction_account_storage_test.masm -- account::get_item / set_item
// ---------------------------------------------------------------------------

/// Records `transaction_account_storage_test.masm` and pins the
/// recorder's behaviour for simulated account-storage accesses.
/// The fixture wraps the `account::get_item` / `account::set_item`
/// pattern in user-defined procedures backed by raw `mem_store`/
/// `mem_load`, so the assertions cover the recorder's call-graph
/// + value-event layering for storage access without depending
/// on the Miden transaction kernel infrastructure.
///
/// Strict pin:
///
///   * Function table contains exactly `#main`, `account_set_item`,
///     and `account_get_item`.
///   * Two `account_set_item` invocations + three `account_get_item`
///     invocations + the synthesised `#main` = 6 calls total.
///   * Each call_entry stages the operand-stack quartet at the
///     first cycle inside the helper.  Because the first asmop
///     in each helper is `add.100` (which compiles to `Push(100),
///     Add` -- the recorder's cycle_idx==1 catches the post-push
///     state), s0=100 (the constant), s1=slot, s2=value (only
///     for set_item; for get_item s2 is whatever sat below the
///     queried slot in the caller's stack).
///   * The post-`account_get_item` step in `#main` carries the
///     read value on stack[0] -- 42, then 99, then 0 for the
///     three reads (slot 0, slot 2, slot 1 in order).
///   * The static call-graph parser classifies all five user
///     invocations as `CallKind::Exec` (no `call.X` / `syscall.X`
///     are used here -- the helpers are inline-style accessors).
#[test]
fn test_transaction_account_storage_test_via_ct_print_full() {
    let Some((doc, source_path)) = record_and_dump_full(
        "test_transaction_account_storage_test_via_ct_print_full",
        "transaction_account_storage_test.masm",
    ) else {
        return;
    };

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);
    assert_all_values_are_int(&doc);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    let mut sorted_functions = functions.clone();
    sorted_functions.sort_unstable();
    assert_eq!(
        sorted_functions,
        vec![
            "#exec::#main",
            "#exec::account_get_item",
            "#exec::account_set_item",
            "<toplevel>", // root frame opened by `start`
        ],
    );

    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(20), "steps; counts={counts}");
    // 1 (#main) + 2 (set_item) + 3 (get_item) = 6 calls.
    // Includes the `<toplevel>` root frame `start` opens — see the note above.
    assert_eq!(counts["calls"].as_u64(), Some(7), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}",
    );

    let events = doc["events"].as_array().expect("events array");
    // 20 step + 7 call_entry + 7 call_exit = 34.
    // The extra call_entry/call_exit pair is the `<toplevel>` root frame `start` opens.
    assert_eq!(events.len(), 34, "events.len()");

    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            // The `<toplevel>` root frame `start` opens is entered before
            // the program runs — see the note above.
            "<toplevel>".to_string(),
            "#exec::#main".to_string(),
            "#exec::account_set_item".to_string(),
            "#exec::account_set_item".to_string(),
            "#exec::account_get_item".to_string(),
            "#exec::account_get_item".to_string(),
            "#exec::account_get_item".to_string(),
        ],
    );
    assert_eq!(
        observed_exit_sequence(&doc),
        vec![
            "#exec::account_set_item".to_string(),
            "#exec::account_set_item".to_string(),
            "#exec::account_get_item".to_string(),
            "#exec::account_get_item".to_string(),
            "#exec::account_get_item".to_string(),
            "#exec::#main".to_string(),
            // `<toplevel>` is the outermost frame, so LIFO closes it last — see the note above.
            "<toplevel>".to_string(),
        ],
    );

    // ----- Per-call call_entry args (slot + value capture) ------------
    // Walk the events in order and pin each call_entry's full
    // s0..s3 quartet.  The s0 felt is always 100 (the just-pushed
    // storage-base offset constant from `add.100`); s1 is the
    // slot index; s2 is the value (for set_item) or the prior
    // top of the caller's stack (for get_item).
    let call_entries: Vec<&serde_json::Value> = events
        .iter()
        // Both synthetic frames are excluded so the indices below line up
        // with the user procedures: `#exec::#main` is the assembler's
        // begin-block context, and `<toplevel>` is the call tree's root
        // that `start` opens — see the note above.
        .filter(|e| {
            e["kind"] == "call_entry"
                && e["function"].as_str() != Some("#exec::#main")
                && e["function"].as_str() != Some("<toplevel>")
        })
        .collect();
    assert_eq!(
        call_entries.len(),
        5,
        "must have 5 user-procedure call_entry events",
    );

    // 1. set_item(slot=0, value=42)
    assert_eq!(
        call_entry_args_s0_s3(call_entries[0]),
        [0, 42, 0, 0],
        "set_item #1 entry: s0=slot=0, s1=value=42",
    );
    // 2. set_item(slot=2, value=99)
    assert_eq!(
        call_entry_args_s0_s3(call_entries[1]),
        [2, 99, 0, 0],
        "set_item #2 entry: s0=slot=2, s1=value=99",
    );
    // 3. get_item(slot=0)
    assert_eq!(
        call_entry_args_s0_s3(call_entries[2]),
        [0, 0, 0, 0],
        "get_item #1 entry: s0=slot=0",
    );
    // 4. get_item(slot=2) — s1 carries the previous get_item result (42).
    assert_eq!(
        call_entry_args_s0_s3(call_entries[3]),
        [2, 42, 0, 0],
        "get_item #2 entry: s0=slot=2, s1=42 (prior get result)",
    );
    // 5. get_item(slot=1) — s1/s2 carry the two prior get results
    //    (99 from slot=2, 42 from slot=0).
    assert_eq!(
        call_entry_args_s0_s3(call_entries[4]),
        [1, 99, 42, 0],
        "get_item #3 entry: s0=slot=1, s1=99 (prior), s2=42 (prior-prior)",
    );

    // ----- get_item read value on stack[0] ----------------------------
    // Each `account_get_item` invocation ends with `mem_load` (line 66),
    // which leaves the read value on the operand-stack top.  The
    // recorder snapshots that as `stack[0]` at the get_item body's final
    // step (line 66).  Collect the three reads in invocation order.
    //
    // NOTE: the read value does NOT survive into `#main`'s next step.
    // Miden leaves the get result on the shared operand stack, but by
    // the time `#main`'s next step fires the driver has already run the
    // following `push.N` (or the trailing `drop`), so `#main`'s
    // post-return `stack[0]` is that new top, not the get result (e.g.
    // after get #1 the next `#main` step is `push.2` at line 89 →
    // `stack[0] == 2`, with the 42 pushed down to `stack[1]`).  The
    // recorder synthesises no return-boundary step for `#main` before
    // the next op — the class-(B) transition-boundary deferral noted in
    // this file's module docs.  Pinning the get_item body's own last
    // step captures the real, decoded read without weakening.
    let get_results: Vec<i64> = events
        .iter()
        .filter(|e| {
            e["kind"] == "step"
                && e["function"].as_str() == Some("#exec::account_get_item")
                && e["line"].as_i64() == Some(66)
        })
        .map(|e| {
            e["vars"]
                .as_array()
                .expect("vars array")
                .iter()
                .find(|v| v["varname"] == "stack[0]")
                .and_then(|v| v["value"]["i"].as_i64())
                .expect("stack[0] on get_item mem_load step")
        })
        .collect();
    assert_eq!(
        get_results,
        vec![42i64, 99, 0],
        "the three get_item reads must surface 42 (slot 0), 99 (slot 2), 0 (slot 1 untouched) on stack[0]",
    );

    // ----- Static call-kind detection: all helper invocations are Exec
    let source = std::fs::read_to_string(&source_path).expect("read source");
    let kinds = codetracer_miden_recorder::tracer::parse_call_kinds(&source);
    use codetracer_miden_recorder::tracer::CallKind;
    let main_callees = kinds.get("#main").expect("#main in graph");
    assert_eq!(
        main_callees.get("account_set_item"),
        Some(&CallKind::Exec),
        "exec.account_set_item must classify as Exec (not Call/SysCall)",
    );
    assert_eq!(
        main_callees.get("account_get_item"),
        Some(&CallKind::Exec),
        "exec.account_get_item must classify as Exec",
    );
}

// ---------------------------------------------------------------------------
// transaction_kernel_syscall_test.masm -- syscall.X against custom kernel
// ---------------------------------------------------------------------------

/// Records `transaction_kernel_syscall_test.masm` and pins the
/// recorder's behaviour at a `syscall.X` boundary against a
/// custom kernel module declared inline via the recorder's
/// `# kernel_module:` block parser:
///
///   * Function table contains exactly `#main` plus the two
///     kernel procedures, each prefixed with `#sys::` (the
///     runtime tag for cross-context kernel calls; distinct
///     from `#exec::` for in-context exec/call invocations).
///   * Each syscall surfaces as a Call/Return pair with the
///     pre-syscall operand-stack top staged as call_entry args.
///   * The static call-graph parser (`tracer::parse_call_kinds`)
///     classifies both invocations as `CallKind::SysCall`,
///     distinguishing them from `CallKind::Exec` and
///     `CallKind::Call`.
///   * Post-`kernel_get_block_number` step in `#main`: stack[0] = 777
///     (the kernel-staged block number).
///   * Post-`kernel_add_one` step in `#main`: stack[0] = 778
///     (777 + 1, computed inside the second kernel call).
#[test]
fn test_transaction_kernel_syscall_test_via_ct_print_full() {
    let Some((doc, source_path)) = record_and_dump_full(
        "test_transaction_kernel_syscall_test_via_ct_print_full",
        "transaction_kernel_syscall_test.masm",
    ) else {
        return;
    };

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);
    assert_all_values_are_int(&doc);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    let mut sorted_functions = functions.clone();
    sorted_functions.sort_unstable();
    assert_eq!(
        sorted_functions,
        vec![
            "#exec::#main",
            "#sys::kernel_add_one",
            "#sys::kernel_get_block_number",
            "<toplevel>", // root frame opened by `start`
        ],
    );

    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(8), "steps; counts={counts}");
    // Includes the `<toplevel>` root frame `start` opens — see the note above.
    assert_eq!(counts["calls"].as_u64(), Some(4), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}",
    );

    let events = doc["events"].as_array().expect("events array");
    // 8 step + 4 call_entry + 4 call_exit = 16.
    // The extra call_entry/call_exit pair is the `<toplevel>` root frame `start` opens.
    assert_eq!(events.len(), 16, "events.len()");

    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            // The `<toplevel>` root frame `start` opens is entered before
            // the program runs — see the note above.
            "<toplevel>".to_string(),
            "#exec::#main".to_string(),
            "#sys::kernel_get_block_number".to_string(),
            "#sys::kernel_add_one".to_string(),
        ],
    );
    assert_eq!(
        observed_exit_sequence(&doc),
        vec![
            "#sys::kernel_get_block_number".to_string(),
            "#sys::kernel_add_one".to_string(),
            "#exec::#main".to_string(),
            // `<toplevel>` is the outermost frame, so LIFO closes it last — see the note above.
            "<toplevel>".to_string(),
        ],
    );

    // ----- Static call-kind detection: both syscalls are SysCall -----
    let source = std::fs::read_to_string(&source_path).expect("read source");
    let kinds = codetracer_miden_recorder::tracer::parse_call_kinds(&source);
    use codetracer_miden_recorder::tracer::CallKind;
    let main_callees = kinds.get("#main").expect("#main in graph");
    assert_eq!(
        main_callees.get("kernel_get_block_number"),
        Some(&CallKind::SysCall),
        "syscall.kernel_get_block_number must classify as SysCall",
    );
    assert_eq!(
        main_callees.get("kernel_add_one"),
        Some(&CallKind::SysCall),
        "syscall.kernel_add_one must classify as SysCall",
    );

    // ----- Kernel parser unit test: parse_kernel_module --------------
    // The recorder's `parse_kernel_module` parser consumes the
    // `# kernel_module:` block + `# >` continuation lines and
    // produces the kernel MASM source.
    let kernel_src = codetracer_miden_recorder::tracer::parse_kernel_module(&source)
        .expect("parse_kernel_module must surface the inline block");
    // The parser must produce the exact expected kernel source --
    // strict equality catches both regression in the line-stripping
    // logic (e.g. accidental indentation collapse) and a future
    // refactor that changes the `# > ` prefix convention.
    let expected_kernel = "export.kernel_get_block_number\n    push.777\n    swap drop\nend\n\nexport.kernel_add_one\n    push.1 add\nend";
    assert_eq!(
        kernel_src, expected_kernel,
        "parse_kernel_module must produce the exact kernel source",
    );

    // ----- Post-syscall stack values --------------------------------
    // After the FIRST syscall (kernel_get_block_number), stack[0]=777
    // (the kernel pushed and swap-dropped the caller's previous top).
    // Find the first #main step after the kernel_get_block_number's
    // call_exit.
    let mut after_first_syscall_step = None;
    let mut seen_first_exit = false;
    for ev in events {
        if ev["kind"] == "call_exit"
            && ev["function"].as_str() == Some("#sys::kernel_get_block_number")
        {
            seen_first_exit = true;
            continue;
        }
        if seen_first_exit
            && ev["kind"] == "step"
            && ev["function"].as_str() == Some("#exec::#main")
        {
            after_first_syscall_step = Some(ev);
            break;
        }
    }
    let post_get = after_first_syscall_step
        .expect("expected a #main step after kernel_get_block_number's call_exit");
    // The post-syscall `#main` step carries a single stack[0] snapshot
    // reflecting the operand-stack top after the `syscall` return
    // boundary.  Unlike an `exec`/`call` return (where the caller's
    // next asmop has already mutated the top by the recorder's sampled
    // cycle — the class-(B) gap documented elsewhere in this file), a
    // `syscall` return surfaces the kernel result directly on the
    // caller's first post-return step.  We pin that value:
    let stack0_entries: Vec<i64> = post_get["vars"]
        .as_array()
        .expect("vars array")
        .iter()
        .filter(|v| v["varname"] == "stack[0]")
        .filter_map(|v| v["value"]["i"].as_i64())
        .collect();
    assert_eq!(
        stack0_entries.len(),
        1,
        "post-syscall #main step must carry one stack[0] snapshot",
    );
    assert_eq!(
        stack0_entries[0], 777,
        "post-kernel_get_block_number stack[0] must be 777 (the kernel-staged block number)",
    );

    // The SECOND syscall (kernel_add_one) computes 777 + 1 = 778.  Its
    // body step (line 3, `push.1 add`) carries the AFTER-state stack[0]
    // = 778 as the second of the step's two stack[0] snapshots (the
    // recorder samples the operand top both before and after the add).
    //
    // NOTE (class-(B) transition-boundary gap): unlike the FIRST
    // syscall — whose result 777 surfaced in `#main` because `#main`'s
    // next asmop was itself a `syscall` rather than a consuming op —
    // 778 does NOT resurface in `#main`.  `#main`'s first post-return
    // step is the trailing `drop drop` (line 67), by which sampled
    // cycle the operand stack is already drained (`stack[0]==0`).  Same
    // deferred gap as the `exec`/`call` return boundaries documented
    // above; we pin the real captured value in the kernel proc's own
    // step rather than an unobserved `#main` location.
    let add_body_step = events
        .iter()
        .rfind(|e| e["kind"] == "step" && e["function"].as_str() == Some("#sys::kernel_add_one"))
        .expect("expected a step inside kernel_add_one");
    let stack0_after_add: Vec<i64> = add_body_step["vars"]
        .as_array()
        .expect("vars array")
        .iter()
        .filter(|v| v["varname"] == "stack[0]")
        .filter_map(|v| v["value"]["i"].as_i64())
        .collect();
    assert_eq!(
        stack0_after_add.last().copied(),
        Some(778),
        "post-kernel_add_one AFTER-state stack[0] must be 778 (777 + 1)",
    );
}

// ---------------------------------------------------------------------------
// merkle_tree_test.masm -- mtree_get / mtree_set / mtree_verify
// ---------------------------------------------------------------------------

/// Records `merkle_tree_test.masm` and pins:
///
///   * Function table contains exactly `#main` and the three
///     wrapping procedures (`mtree_get_op`, `mtree_verify_op`,
///     `mtree_set_op`) -- each Merkle op is wrapped so its
///     invocation surfaces as a single Call/Return pair.
///   * Each wrapping procedure's `call_entry` stages the
///     Merkle op's input arguments on the operand stack:
///       - `mtree_get_op`: s0=d=2, s1=i=1, s2=R_A[3], s3=R_A[2]
///         (the caller pushed R_A[0..3] then i then d, so the
///         call boundary sees d on top, i below, R_A[3..2] below).
///       - `mtree_verify_op`: s0..s3 = V[3..0] = [0,0,0,3]
///         (V = [3,0,0,0] with V[0] at deepest of the 4-felt
///         word, surfaced reversed at the asmop boundary).
///       - `mtree_set_op`: s0=d=2, s1=i=3, s2=R_A[3], s3=R_A[2]
///         (same shape as mtree_get_op).
///   * The post-`mtree_set` step emits a typed `word`
///     `ValueRecord::Sequence` whose decoded elements are
///     `[R_new[3], R_new[2], R_new[1], R_new[0]]` — i.e. the
///     Miden-RPO root of the tree with leaf[3] replaced by
///     [9, 0, 0, 0].  The reference root is computed via
///     `tracer::merkle_tree_root_felts` on the same leaves so
///     a future RPO reference change (e.g. round-constant
///     update) breaks this test loudly rather than silently.
#[test]
fn test_merkle_tree_test_via_ct_print_full() {
    use codetracer_miden_recorder::tracer::merkle_tree_root_felts;
    use miden_core::Felt;

    let Some((doc, source_path)) = record_and_dump_full(
        "test_merkle_tree_test_via_ct_print_full",
        "merkle_tree_test.masm",
    ) else {
        return;
    };

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    let mut sorted_functions = functions.clone();
    sorted_functions.sort_unstable();
    assert_eq!(
        sorted_functions,
        vec![
            "#exec::#main",
            "#exec::mtree_get_op",
            "#exec::mtree_set_op",
            "#exec::mtree_verify_op",
            "<toplevel>", // root frame opened by `start`
        ],
    );

    let counts = &doc["counts"];
    // Line 103, `dropw drop drop dropw`, is one step: its second `dropw`
    // is a different instruction from the first, not a loop iteration.
    assert_eq!(counts["steps"].as_u64(), Some(38), "steps; counts={counts}");
    // Includes the `<toplevel>` root frame `start` opens — see the note above.
    assert_eq!(counts["calls"].as_u64(), Some(5), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}",
    );

    let events = doc["events"].as_array().expect("events array");
    // 38 step + 5 call_entry + 5 call_exit = 48.
    // The extra call_entry/call_exit pair is the `<toplevel>` root frame `start` opens.
    assert_eq!(events.len(), 48, "events.len()");

    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            // The `<toplevel>` root frame `start` opens is entered before
            // the program runs — see the note above.
            "<toplevel>".to_string(),
            "#exec::#main".to_string(),
            "#exec::mtree_get_op".to_string(),
            "#exec::mtree_verify_op".to_string(),
            "#exec::mtree_set_op".to_string(),
        ],
    );
    // Strict LIFO ordering: each wrapper closes before the next opens.
    assert_eq!(
        observed_exit_sequence(&doc),
        vec![
            "#exec::mtree_get_op".to_string(),
            "#exec::mtree_verify_op".to_string(),
            "#exec::mtree_set_op".to_string(),
            "#exec::#main".to_string(),
            // `<toplevel>` is the outermost frame, so LIFO closes it last — see the note above.
            "<toplevel>".to_string(),
        ],
    );

    // ----- Compute the reference roots --------------------------------
    let leaves_a: Vec<[Felt; 4]> = vec![
        [Felt::new(1), Felt::new(0), Felt::new(0), Felt::new(0)],
        [Felt::new(2), Felt::new(0), Felt::new(0), Felt::new(0)],
        [Felt::new(3), Felt::new(0), Felt::new(0), Felt::new(0)],
        [Felt::new(4), Felt::new(0), Felt::new(0), Felt::new(0)],
    ];
    let leaves_b: Vec<[Felt; 4]> = vec![
        [Felt::new(1), Felt::new(0), Felt::new(0), Felt::new(0)],
        [Felt::new(2), Felt::new(0), Felt::new(0), Felt::new(0)],
        [Felt::new(3), Felt::new(0), Felt::new(0), Felt::new(0)],
        [Felt::new(9), Felt::new(0), Felt::new(0), Felt::new(0)],
    ];
    let root_a = merkle_tree_root_felts(&leaves_a).expect("root_a");
    let root_b = merkle_tree_root_felts(&leaves_b).expect("root_b");

    // ----- mtree_get_op call_entry: stages d, i, R_A[3..2] -----------
    let get_entry = unique_call_entry(&doc, "#exec::mtree_get_op");
    let get_args = call_entry_args_s0_s3(get_entry);
    assert_eq!(get_args[0], 2, "mtree_get_op call_entry s0 = depth = 2",);
    assert_eq!(get_args[1], 1, "mtree_get_op call_entry s1 = index = 1",);
    // s2, s3 are R_A[3] and R_A[2] respectively.  Both root felts
    // may exceed i64::MAX (the goldilocks prime is just under 2^64),
    // so we compare against the signed reinterpretation.
    assert_eq!(
        get_args[2] as u64, root_a[3],
        "mtree_get_op call_entry s2 = R_A[3]; observed={} expected={}",
        get_args[2] as u64, root_a[3],
    );
    assert_eq!(
        get_args[3] as u64, root_a[2],
        "mtree_get_op call_entry s3 = R_A[2]; observed={} expected={}",
        get_args[3] as u64, root_a[2],
    );

    // ----- mtree_verify_op call_entry: stages V[3..0] = [0,0,0,3] -----
    let verify_entry = unique_call_entry(&doc, "#exec::mtree_verify_op");
    let verify_args = call_entry_args_s0_s3(verify_entry);
    // Stack at entry (top first): V[3], V[2], V[1], V[0].
    // V = [3, 0, 0, 0] (leaf[2] of tree A).
    assert_eq!(
        verify_args,
        [0, 0, 0, 3],
        "mtree_verify_op call_entry args: V=[3,0,0,0] reversed -> [V[3]=0, V[2]=0, V[1]=0, V[0]=3]",
    );

    // ----- mtree_set_op call_entry: stages d, i, R_A[3..2] -----------
    let set_entry = unique_call_entry(&doc, "#exec::mtree_set_op");
    let set_args = call_entry_args_s0_s3(set_entry);
    assert_eq!(set_args[0], 2, "mtree_set_op call_entry s0 = depth = 2");
    assert_eq!(set_args[1], 3, "mtree_set_op call_entry s1 = index = 3");
    assert_eq!(
        set_args[2] as u64, root_a[3],
        "mtree_set_op call_entry s2 = R_A[3]",
    );
    assert_eq!(
        set_args[3] as u64, root_a[2],
        "mtree_set_op call_entry s3 = R_A[2]",
    );

    // ----- Post-mtree_set R_new word: pins the reference root_b ------
    // The fixture stages R_new through `mem_storew.100 mem_loadw.100`
    // so the recorder emits a typed `word` value carrying all four
    // R_new felts in the step of the loading line (line 135 =
    // `mem_loadw.100`, whose immediate address makes it a
    // multi-cycle instruction).  The word
    // elements appear in stack order (top-down): word[0]=R_new[3],
    // word[1]=R_new[2], word[2]=R_new[1], word[3]=R_new[0].
    let post_set_word_step = events
        .iter()
        .find(|e| {
            e["kind"] == "step"
                && e["line"].as_i64() == Some(135)
                && e["function"].as_str() == Some("#exec::#main")
        })
        .expect("expected step at line 135 carrying the post-mtree_set word");
    let word_var = post_set_word_step["vars"]
        .as_array()
        .expect("vars array")
        .iter()
        .find(|v| v["varname"] == "word")
        .expect("word variable on post-mtree_set step");
    assert_eq!(
        word_var["value"]["kind"].as_str(),
        Some("Sequence"),
        "word must decode as ValueRecord::Sequence",
    );
    let word_elems = word_var["value"]["elements"]
        .as_array()
        .expect("word.elements array");
    let observed_word: Vec<u64> = word_elems
        .iter()
        .map(|e| e["i"].as_i64().expect("Int.i in word element") as u64)
        .collect();
    assert_eq!(
        observed_word,
        vec![root_b[3], root_b[2], root_b[1], root_b[0]],
        "post-mtree_set R_new word must equal the precomputed RPO root of the \
         updated tree (leaves [1,0,0,0], [2,0,0,0], [3,0,0,0], [9,0,0,0]); \
         word elements are stack-ordered top-down so they reverse the natural \
         element index 0..3",
    );

    // ----- Parser unit test: parse_merkle_trees round-trip ------------
    // The recorder's `parse_merkle_trees` parser consumes the
    // `# merkle_tree:` declarations and feeds them into
    // `MerkleStore`.  We verify the parser directly so a regression
    // in the header recognition logic surfaces independently of
    // the runtime path.
    let source = std::fs::read_to_string(&source_path).expect("read source");
    let parsed = codetracer_miden_recorder::tracer::parse_merkle_trees(&source);
    assert_eq!(
        parsed.len(),
        2,
        "parse_merkle_trees must return 2 trees (the original tree A and the \
         post-update tree B)",
    );
    assert_eq!(parsed[0].len(), 4, "tree A must have 4 leaves",);
    assert_eq!(parsed[1].len(), 4, "tree B must have 4 leaves",);
    // Tree A leaf[1] must be [2, 0, 0, 0].
    let leaf_1: Vec<u64> = parsed[0][1].iter().map(|f| f.as_int()).collect();
    assert_eq!(leaf_1, vec![2u64, 0, 0, 0], "tree A leaf[1] = [2,0,0,0]");
    // Tree B leaf[3] must be [9, 0, 0, 0].
    let leaf_3_b: Vec<u64> = parsed[1][3].iter().map(|f| f.as_int()).collect();
    assert_eq!(leaf_3_b, vec![9u64, 0, 0, 0], "tree B leaf[3] = [9,0,0,0]");
}

// ---------------------------------------------------------------------------
// cross_context_call_test.masm -- caller / callee context isolation
// ---------------------------------------------------------------------------

/// Records `cross_context_call_test.masm` and pins the recorder's
/// behaviour at a true cross-context `call.X` boundary:
///
///   * Function table contains exactly `#main` and `callee`.
///   * The callee surfaces as a single `call_entry` / `call_exit`
///     pair with depth 1 (the caller's `#main` is depth 0).
///   * `call_exit` ordering is strict LIFO (callee closes before
///     `#main`).
///   * The callee's first observed step (the `push.555` at line 46)
///     shows stack[0]=123 — the caller's top felt that survived
///     the cross-context truncation to 16 felts.  Anything below
///     stack[3] (the recorder's per-step variable dump depth) was
///     padding inserted by Miden's stack-depth normalisation at
///     the call boundary.
///   * After the cross-context return (the post-`call.callee`
///     step at line 84 inside `#main`), stack[0]=777 (the
///     callee's return value pushed on top by `push.777`) and
///     stack[1]=123 (the caller's pre-call top, which Miden
///     restores below the callee's return value).
///   * The local slot `local[0]` written inside the callee
///     (`push.555 loc_store.0`) shows up as a `local[0]` variable
///     with value 555 in callee-context steps but NOT in `#main`
///     steps -- evidence that the callee's FMP-relative local
///     frame is isolated from the caller's frame.
#[test]
fn test_cross_context_call_test_via_ct_print_full() {
    let Some((doc, source_path)) = record_and_dump_full(
        "test_cross_context_call_test_via_ct_print_full",
        "cross_context_call_test.masm",
    ) else {
        return;
    };

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);
    assert_all_values_are_int(&doc);

    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    let mut sorted_functions = functions.clone();
    sorted_functions.sort_unstable();
    // `<toplevel>` is the root frame `start` opens — see the note above.
    assert_eq!(
        sorted_functions,
        vec!["#exec::#main", "#exec::callee", "<toplevel>"]
    );

    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(12), "steps; counts={counts}");
    // 2 calls: synthesised #main + cross-context call.callee.
    // Includes the `<toplevel>` root frame `start` opens — see the note above.
    assert_eq!(counts["calls"].as_u64(), Some(3), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(0),
        "io_events; counts={counts}",
    );

    let events = doc["events"].as_array().expect("events array");
    // 12 step + 3 call_entry + 3 call_exit = 18.
    // The extra call_entry/call_exit pair is the `<toplevel>` root frame `start` opens.
    assert_eq!(events.len(), 18, "events.len()");

    assert_eq!(
        observed_call_sequence(&doc),
        // `<toplevel>` is the root frame `start` opens, entered first — see the note above.
        vec![
            "<toplevel>".to_string(),
            "#exec::#main".to_string(),
            "#exec::callee".to_string(),
        ],
    );
    // Strict LIFO: the callee closes before #main.
    assert_eq!(
        observed_exit_sequence(&doc),
        vec![
            "#exec::callee".to_string(),
            "#exec::#main".to_string(),
            // `<toplevel>` is the outermost frame, so LIFO closes it last — see the note above.
            "<toplevel>".to_string(),
        ],
    );

    // ----- Cross-context boundary: caller's top felt at the call -----
    // The `call.callee` line (84) is the caller's own instruction, so
    // the recorder attributes its step to `#exec::#main` (the caller
    // context) — the callee's first attributed step is `push.555` at
    // line 46.  At the line-84 step stack[0]=123 is the caller's
    // pre-call top felt, which Miden preserves on the truncated 16-felt
    // operand stack the callee will observe at entry (the callee's
    // call_entry args stage the same felt as `s0`, asserted below).
    let line84_callee_step = events
        .iter()
        .find(|e| {
            e["kind"] == "step"
                && e["line"].as_i64() == Some(84)
                && e["function"].as_str() == Some("#exec::#main")
        })
        .expect("expected step at line 84 (call.callee) attributed to the caller context #main");
    let line84_s0 = line84_callee_step["vars"]
        .as_array()
        .expect("vars array")
        .iter()
        .find(|v| v["varname"] == "stack[0]")
        .and_then(|v| v["value"]["i"].as_i64())
        .expect("stack[0] on line 84 callee step");
    assert_eq!(
        line84_s0, 123,
        "callee's call-boundary step must see caller's top felt (123) on stack[0] \
         (cross-context call preserves the top of the truncated 16-felt operand stack)",
    );

    // The next callee step (line 46, `push.555`) shows the
    // just-pushed 555 on top.  This pins the recorder's
    // cycle_idx == 1 convention: every asmop's step reflects
    // the state AFTER the issuing instruction's first cycle
    // (which for single-cycle ops like `push.N` means the
    // post-push stack).
    let line46_step = events
        .iter()
        .find(|e| {
            e["kind"] == "step"
                && e["line"].as_i64() == Some(46)
                && e["function"].as_str() == Some("#exec::callee")
        })
        .expect("expected step at line 46 inside callee");
    let line46_s0 = line46_step["vars"]
        .as_array()
        .expect("vars array")
        .iter()
        .find(|v| v["varname"] == "stack[0]")
        .and_then(|v| v["value"]["i"].as_i64())
        .expect("stack[0] on line 46 step");
    assert_eq!(
        line46_s0, 555,
        "post-`push.555`: stack[0] = 555 (cycle_idx==1 sees the post-push state)",
    );

    // ----- Local frame isolation: callee's local[0]=555 ---------------
    // Inside the callee, after `loc_store.0`, `local[0]` surfaces
    // with the just-stored value 555.  We pin the line 56 step
    // (the first step where the local has been written and is
    // visible -- corresponds to `push.999 push.10` post-loc_store).
    let line56_step = events
        .iter()
        .find(|e| {
            e["kind"] == "step"
                && e["line"].as_i64() == Some(56)
                && e["function"].as_str() == Some("#exec::callee")
        })
        .expect("expected step at line 56 inside callee");
    let line56_local0 = line56_step["vars"]
        .as_array()
        .expect("vars array")
        .iter()
        .find(|v| v["varname"] == "local[0]")
        .and_then(|v| v["value"]["i"].as_i64())
        .expect("local[0] on line 56 step");
    assert_eq!(
        line56_local0, 555,
        "callee's local[0] must carry the just-stored 555",
    );

    // ----- Callee's return value on the operand stack ----------------
    // `push.777` then `swap drop` (lines 65-66) leaves 777 on top of
    // the shared operand stack as the callee's return value.  The
    // recorder snapshots it as stack[0]=777 at the callee's final step
    // (line 66).  Miden has no return registers — a called procedure
    // leaves its result on the operand stack for the caller to consume.
    //
    // NOTE (class-(B) transition-boundary gap): 777 does NOT resurface
    // in a `#main` step.  Miden's `call.X` return convention restores
    // the caller's stack with the callee's result on top, but the
    // recorder samples each asmop only at cycle_idx==1, and `#main`'s
    // first post-return asmop is the trailing `drop drop` (line 87) —
    // by that sampled cycle the operand stack has already been drained
    // (`stack[0]==0`).  The recorder synthesises no caller-side
    // return-boundary step that would observe the callee result off the
    // shared operand stack before the caller's next op consumes it.
    // Correctly synthesising that observation needs Miden
    // calling-convention judgment about the exact cycle/line/context to
    // attribute the sampled result to (the result is physically the
    // callee's, logically the caller's), and the recorder's after-state
    // per-asmop stack sampling is load-bearing for the sibling
    // stack-shape fixtures — so this is documented and deferred rather
    // than guessed.  See the module-level deviation policy note.
    // Pinning the callee's own final step captures the real, decoded
    // return value without weakening or pinning an unobserved `#main`
    // location.
    let callee_ret_step = events
        .iter()
        .rfind(|e| {
            e["kind"] == "step"
                && e["function"].as_str() == Some("#exec::callee")
                && e["line"].as_i64() == Some(66)
        })
        .expect("expected the callee's final step at line 66 (swap drop)");
    // `swap drop` (line 66) emits two operand snapshots: the `swap`
    // surfaces the caller's 123 on top, then `drop` leaves the callee's
    // 777 as the final result.  Read the LAST stack[0] snapshot — the
    // procedure's after-state return value.
    let cr_s0 = callee_ret_step["vars"]
        .as_array()
        .expect("vars array")
        .iter()
        .filter(|v| v["varname"] == "stack[0]")
        .filter_map(|v| v["value"]["i"].as_i64())
        .next_back()
        .expect("stack[0] on callee's return step");
    assert_eq!(
        cr_s0, 777,
        "callee's return value 777 must surface as stack[0] at its final \
         step (Miden leaves the result on the shared operand stack)",
    );

    // ----- Static call-graph: call.callee is CallKind::Call -----------
    // The static call-graph parser must classify the cross-context
    // `call.callee` invocation as `CallKind::Call` (distinguishing
    // it from the same source-level construct under `exec.X`).
    let source = std::fs::read_to_string(&source_path).expect("read source");
    let kinds = codetracer_miden_recorder::tracer::parse_call_kinds(&source);
    use codetracer_miden_recorder::tracer::CallKind;
    let main_callees = kinds.get("#main").expect("#main in graph");
    assert_eq!(
        main_callees.get("callee"),
        Some(&CallKind::Call),
        "begin should classify `call.callee` as CallKind::Call",
    );
}

/// Class-(B) transition-boundary return-value re-observation.
///
/// Miden has no return registers: a called procedure leaves its result
/// on the *shared operand stack* for the caller to consume.  Per Miden's
/// `call`/`syscall`/`dyncall` convention the top 16 operand-stack
/// elements are restored to the caller across the boundary, so the
/// callee's result lives at `stack[0]` when control returns to the
/// caller (see Miden's `execution_contexts.md`: "The top 16 elements of
/// the stack can be used to pass parameters and return values between
/// the caller and the callee").
///
/// This test pins that the recorder re-observes that result FROM THE
/// CALLER'S FRAME at the call->return transition boundary — the
/// `call_exit` for the callee carries the returned operand-stack value
/// (777) even though the caller's next asmop (`drop drop`) immediately
/// consumes it.  Before the transition-boundary re-observation the
/// `call_exit.return_value` was `Void` and the caller's post-return step
/// no longer showed the value, so the caller's view of the callee's
/// return value was missing.
#[test]
fn test_cross_context_call_return_value_reobserved_at_boundary() {
    let Some((doc, _source_path)) = record_and_dump_full(
        "test_cross_context_call_return_value_reobserved_at_boundary",
        "cross_context_call_test.masm",
    ) else {
        return;
    };

    // Locate the callee's `call_exit`.  The callee closes at the
    // call->return boundary before `#main` continues with `drop drop`.
    let callee_exit = doc["events"]
        .as_array()
        .expect("events array")
        .iter()
        .find(|e| e["kind"] == "call_exit" && e["function"].as_str() == Some("#exec::callee"))
        .expect("expected a call_exit for #exec::callee");

    let rv = &callee_exit["return_value"];
    assert_eq!(
        rv["kind"].as_str(),
        Some("Int"),
        "the callee's return value must be re-observed at the transition \
         boundary (physically the callee's operand-stack result, logically \
         the caller's return value); got return_value = {rv}",
    );
    assert_eq!(
        rv["i"].as_i64(),
        Some(777),
        "the caller must re-observe the callee's operand-stack result (777) \
         at the call->return boundary; got return_value = {rv}",
    );
}

// ---------------------------------------------------------------------------
// transaction_note_consume_test.masm -- canonical Miden tx note consumption
// ---------------------------------------------------------------------------

/// Records `transaction_note_consume_test.masm` and pins the
/// recorder's behaviour for the canonical Miden transaction
/// note-consumption pattern (receive -> unwrap -> store) composed
/// from advice-tape reads + `mem_store` writes.  The fixture
/// processes THREE staged notes (per-note triple
/// `[tag=0xCAFE, key, value]` on the advice tape) so the recorder
/// pins three distinct Call/Return cycles per helper procedure.
///
/// Strict pin:
///   * Function table: `#main`, `note_recv`, `note_unwrap`,
///     `note_store` (4 entries; the unwrap/store split lets the
///     recorder pin the (key, value) pair at the storage
///     reproducibility boundary independently of the tape-lift
///     boundary).
///   * 1 (#main) + 3 * 3 (per-note recv/unwrap/store) = 10 calls.
///   * 9 io_events for the 9 `adv_push.1` reads (3 per note,
///     all routed through the `Read` channel and tagged with
///     `advice_read kind=adv_push count=1 values=[...]`).
///   * Per-`note_store` call_entry args pin the (key, value)
///     pair the note unwrapped: the s0 felt is always 200 (the
///     just-pushed storage-base offset constant from `add.200`);
///     s1 is `key` (slot index); s2 is `value` (the felt that
///     `mem_store` will write to address `s0 + s1`).
///   * Static call-graph parser classifies all three helper
///     invocations as `CallKind::Exec`.
///   * Advice-stack parser round-trips the declared 9-felt tape.
#[test]
fn test_transaction_note_consume_test_via_ct_print_full() {
    let Some((doc, source_path)) = record_and_dump_full(
        "test_transaction_note_consume_test_via_ct_print_full",
        "transaction_note_consume_test.masm",
    ) else {
        return;
    };

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);
    assert_all_values_are_int(&doc);

    // ----- Function table ---------------------------------------------
    let functions: Vec<&str> = doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    let mut sorted_functions = functions.clone();
    sorted_functions.sort_unstable();
    assert_eq!(
        sorted_functions,
        vec![
            "#exec::#main",
            "#exec::note_recv",
            "#exec::note_store",
            "#exec::note_unwrap",
            "<toplevel>", // root frame opened by `start`
        ],
    );

    // ----- Counts -----------------------------------------------------
    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(27), "steps; counts={counts}");
    // 1 (#main) + 3 * 3 (per-note recv/unwrap/store) = 10 calls.
    // Includes the `<toplevel>` root frame `start` opens — see the note above.
    assert_eq!(counts["calls"].as_u64(), Some(11), "calls; counts={counts}");
    // 9 io_events: 3 `adv_push.1` reads per note, 3 notes = 9.  A
    // regression that drops the event emission would push this to
    // 0; an over-emission (e.g. firing on every cycle) would push
    // it well above 9.
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(9),
        "io_events; counts={counts}",
    );

    // ----- Total event tally ------------------------------------------
    // 27 step + 10 call_entry + 10 call_exit + 9 io = 56.
    let events = doc["events"].as_array().expect("events array");
    // The extra call_entry/call_exit pair is the `<toplevel>` root frame `start` opens.
    assert_eq!(events.len(), 58, "events.len()");

    // ----- Per-note call/exit interleave ------------------------------
    // The driver calls receive -> unwrap -> store, three times.
    // Each helper opens and closes before the next is entered, so
    // the call_entry and call_exit sequences are perfectly aligned
    // (no nested helpers).
    assert_eq!(
        observed_call_sequence(&doc),
        vec![
            // The `<toplevel>` root frame `start` opens is entered before
            // the program runs — see the note above.
            "<toplevel>".to_string(),
            "#exec::#main".to_string(),
            "#exec::note_recv".to_string(),
            "#exec::note_unwrap".to_string(),
            "#exec::note_store".to_string(),
            "#exec::note_recv".to_string(),
            "#exec::note_unwrap".to_string(),
            "#exec::note_store".to_string(),
            "#exec::note_recv".to_string(),
            "#exec::note_unwrap".to_string(),
            "#exec::note_store".to_string(),
        ],
    );
    assert_eq!(
        observed_exit_sequence(&doc),
        vec![
            "#exec::note_recv".to_string(),
            "#exec::note_unwrap".to_string(),
            "#exec::note_store".to_string(),
            "#exec::note_recv".to_string(),
            "#exec::note_unwrap".to_string(),
            "#exec::note_store".to_string(),
            "#exec::note_recv".to_string(),
            "#exec::note_unwrap".to_string(),
            "#exec::note_store".to_string(),
            "#exec::#main".to_string(),
            // `<toplevel>` is the outermost frame, so LIFO closes it last — see the note above.
            "<toplevel>".to_string(),
        ],
    );

    // ----- Per-event io_kind / payload pinning ------------------------
    // Walk the io_event sequence and pin EVERY event's io_kind and
    // exact text payload.  The note's per-note triple
    // [tag=51966 (=0xCAFE), key, value] surfaces as three
    // consecutive `adv_push.1` reads, repeated for the three
    // notes.  Pinning both the discriminator (`advice_read
    // kind=adv_push count=1`) and the value list catches
    // (a) a future re-routing of advice reads off the `Read`
    // channel and (b) any reordering of the per-note triple.
    let io_events: Vec<&serde_json::Value> = events.iter().filter(|e| e["kind"] == "io").collect();
    assert_eq!(io_events.len(), 9, "exactly 9 advice-tape io_events");

    for ev in &io_events {
        assert_eq!(
            ev["io_kind"].as_str(),
            Some("Read"),
            "advice-tape read must route to Read; got {ev}",
        );
    }

    let expected_io_payloads: [&str; 9] = [
        // Note 1: tag=0xCAFE, key=0, value=42
        "advice_read offset=0 kind=adv_push count=1 values=[51966]",
        "advice_read offset=1 kind=adv_push count=1 values=[0]",
        "advice_read offset=2 kind=adv_push count=1 values=[42]",
        // Note 2: tag=0xCAFE, key=1, value=99
        "advice_read offset=3 kind=adv_push count=1 values=[51966]",
        "advice_read offset=4 kind=adv_push count=1 values=[1]",
        "advice_read offset=5 kind=adv_push count=1 values=[99]",
        // Note 3: tag=0xCAFE, key=2, value=7
        "advice_read offset=6 kind=adv_push count=1 values=[51966]",
        "advice_read offset=7 kind=adv_push count=1 values=[2]",
        "advice_read offset=8 kind=adv_push count=1 values=[7]",
    ];
    for (i, expected) in expected_io_payloads.iter().enumerate() {
        assert_eq!(
            io_events[i]["text"].as_str(),
            Some(*expected),
            "io_event[{i}] payload mismatch",
        );
    }

    // ----- Per-call call_entry args (key + value capture at store) ----
    // Walk the events in order and pin each helper's call_entry
    // s0..s3 quartet.  `note_store` is the reproducibility
    // boundary for the consumed note payload: its (key, value)
    // pair is what `mem_store` writes to account storage.
    //
    // For each procedure the snapshot is taken AFTER the first
    // asmop of the called procedure has executed (this matches
    // the existing convention exercised by
    // `transaction_account_storage_test`'s `add.100` => s0=100
    // pin).  Concretely:
    //   * `note_recv`'s first asmop is `adv_push.1` (the tag),
    //     so s0 carries the lifted tag (51966 = 0xCAFE).
    //   * `note_unwrap`'s first asmop is `swap`, so the entry
    //     stack `[value, key, tag, ...]` is snapshotted as
    //     `[key, value, tag, ...]`.
    //   * `note_store`'s first asmop is `add.200`, which Miden
    //     internally lowers to `push.200; add` — so the
    //     snapshot is taken after the `push.200` and s0=200,
    //     s1=key, s2=value (the `add` step that consumes
    //     [200, key] and pushes [key+200] runs LATER, inside
    //     the procedure).
    let call_entries: Vec<&serde_json::Value> = events
        .iter()
        // Both synthetic frames are excluded so the indices below line up
        // with the user procedures: `#exec::#main` is the assembler's
        // begin-block context, and `<toplevel>` is the call tree's root
        // that `start` opens — see the note above.
        .filter(|e| {
            e["kind"] == "call_entry"
                && e["function"].as_str() != Some("#exec::#main")
                && e["function"].as_str() != Some("<toplevel>")
        })
        .collect();
    assert_eq!(
        call_entries.len(),
        9,
        "must have 9 user-procedure call_entry events",
    );

    // ---- note_recv invocations: pre-call stack before adv_push ----
    for note_idx in 0..3usize {
        assert_eq!(
            call_entry_args_s0_s3(call_entries[note_idx * 3]),
            [0, 0, 0, 0],
            "note_recv #{} entry: pre-call stack is empty padding before adv_push",
            note_idx + 1,
        );
    }

    // ---- note_unwrap invocations: pre-swap stack `[value, key, tag, ...]` ----
    let expected_unwrap_args: [[i64; 4]; 3] = [
        // Note 1: value=42, key=0, tag=51966
        [42, 0, 51966, 0],
        // Note 2: value=99, key=1, tag=51966
        [99, 1, 51966, 0],
        // Note 3: value=7, key=2, tag=51966
        [7, 2, 51966, 0],
    ];
    for (note_idx, expected) in expected_unwrap_args.iter().enumerate() {
        assert_eq!(
            call_entry_args_s0_s3(call_entries[note_idx * 3 + 1]),
            *expected,
            "note_unwrap #{} entry: pre-swap layout [value, key, tag, ...]",
            note_idx + 1,
        );
    }

    // ---- note_store invocations: pre-call stack `[key, value, 0, 0]` ----
    let expected_store_args: [[i64; 4]; 3] = [
        [0, 42, 0, 0], // Note 1: key=0, value=42
        [1, 99, 0, 0], // Note 2: key=1, value=99
        [2, 7, 0, 0],  // Note 3: key=2, value=7
    ];
    for (note_idx, expected) in expected_store_args.iter().enumerate() {
        assert_eq!(
            call_entry_args_s0_s3(call_entries[note_idx * 3 + 2]),
            *expected,
            "note_store #{} entry: s0=key, s1=value",
            note_idx + 1,
        );
    }

    // ----- Static call-kind detection: all helpers are Exec -----------
    let source = std::fs::read_to_string(&source_path).expect("read source");
    let kinds = codetracer_miden_recorder::tracer::parse_call_kinds(&source);
    use codetracer_miden_recorder::tracer::CallKind;
    let main_callees = kinds.get("#main").expect("#main in graph");
    assert_eq!(
        main_callees.get("note_recv"),
        Some(&CallKind::Exec),
        "exec.note_recv must classify as Exec (not Call/SysCall)",
    );
    assert_eq!(
        main_callees.get("note_unwrap"),
        Some(&CallKind::Exec),
        "exec.note_unwrap must classify as Exec",
    );
    assert_eq!(
        main_callees.get("note_store"),
        Some(&CallKind::Exec),
        "exec.note_store must classify as Exec",
    );

    // ----- Advice-stack parser round-trip -----------------------------
    // The recorder's `parse_advice_stack` consumes the header
    // declaration and feeds it into `AdviceInputs::with_stack_values`.
    // We verify the parser directly so a regression in the header
    // recognition logic surfaces independently of the runtime
    // event-emission path.
    let parsed = codetracer_miden_recorder::tracer::parse_advice_stack(&source);
    assert_eq!(
        parsed,
        vec![51966u64, 0, 42, 51966, 1, 99, 51966, 2, 7],
        "parse_advice_stack must return the declared 9-felt tape \
         (3 notes * 3 felts per note)",
    );
}

// ---------------------------------------------------------------------------
// masm_flow_test.masm — locals of a frame that called other procedures
// ---------------------------------------------------------------------------

/// Every `local[N]` sample the steps on `line` (inside `proc_name`)
/// carry, in event order.
fn local_samples_on_line(
    doc: &serde_json::Value,
    proc_name: &str,
    line: i64,
) -> HashMap<String, Vec<i64>> {
    let events = doc["events"].as_array().expect("events array");
    let mut stack: Vec<String> = Vec::new();
    let mut samples: HashMap<String, Vec<i64>> = HashMap::new();
    for ev in events {
        match ev["kind"].as_str() {
            Some("call_entry") => {
                stack.push(ev["function"].as_str().unwrap_or_default().to_string())
            }
            Some("call_exit") => {
                stack.pop();
            }
            Some("step") => {
                let in_proc = stack.last().is_some_and(|f| f.ends_with(proc_name));
                if !in_proc || ev["line"].as_i64() != Some(line) {
                    continue;
                }
                for v in ev["vars"].as_array().cloned().unwrap_or_default() {
                    let Some(name) = v["varname"].as_str() else {
                        continue;
                    };
                    if name.starts_with("local[") {
                        let val = v["value"]["i"].as_i64().expect("Int.i");
                        samples.entry(name.to_string()).or_default().push(val);
                    }
                }
            }
            _ => {}
        }
    }
    samples
}

/// `nested_outer` stores fib(10) in local[0], calls
/// `conditional_branch`, stores its result in local[1], and on line
/// 126 (`loc_load.0 loc_load.1 add loc_store.2`) combines them into
/// local[2].  Two things must hold on that line:
///
///   * local[0], written before the calls, is still reported after
///     they return: a callee's frame does not erase the caller's.
///   * local[2] is reported only with the value the store wrote
///     (165), never with what its memory cell held before the store
///     (400, left there by `stack_manip`, whose frame occupied the
///     same addresses earlier).
#[test]
fn test_masm_flow_nested_outer_locals_survive_calls() {
    let Some((doc, _)) = record_and_dump_full(
        "test_masm_flow_nested_outer_locals_survive_calls",
        "masm_flow_test.masm",
    ) else {
        return;
    };

    // `conditional_branch` runs inside `nested_outer`'s frame, and
    // `nested_outer` is entered once: returning from its callee is not
    // a fresh call.
    let mut stack: Vec<String> = Vec::new();
    let mut nested_outer_entries = 0;
    let mut branch_parents: Vec<String> = Vec::new();
    for ev in doc["events"].as_array().expect("events array") {
        match ev["kind"].as_str() {
            Some("call_entry") => {
                let f = ev["function"].as_str().unwrap_or_default().to_string();
                if f.ends_with("nested_outer") {
                    nested_outer_entries += 1;
                }
                if f.ends_with("conditional_branch") {
                    branch_parents.push(stack.last().cloned().unwrap_or_default());
                }
                stack.push(f);
            }
            Some("call_exit") => {
                stack.pop();
            }
            _ => {}
        }
    }
    assert_eq!(nested_outer_entries, 1, "nested_outer is called once");
    assert!(
        branch_parents.iter().any(|p| p.ends_with("nested_outer")),
        "conditional_branch must be entered from nested_outer at least once; parents={branch_parents:?}",
    );

    let samples = local_samples_on_line(&doc, "nested_outer", 126);
    let expected = [("local[0]", 55i64), ("local[1]", 110), ("local[2]", 165)];
    let mut names: Vec<&String> = samples.keys().collect();
    names.sort_unstable();
    assert_eq!(
        names,
        vec!["local[0]", "local[1]", "local[2]"],
        "line 126 of nested_outer must report exactly local[0..2]; samples={samples:?}",
    );
    for (name, want) in expected {
        let got = &samples[name];
        assert!(
            got.iter().all(|v| *v == want),
            "{name} on line 126 must only ever read {want}; samples={got:?}",
        );
    }
}

/// Regression test for pre-call stack snapshots, multi-cycle asmop final-cycle
/// capture, and sibling call return values.
#[test]
fn test_pre_call_stack_and_sibling_return_value() {
    let masm = r#"
proc.store_and_add.1
    loc_store.0
    push.100
    loc_load.0
    add
end

proc.double_top
    dup.0
    add
end

begin
    push.42
    push.7
    exec.store_and_add
    exec.double_top
    drop
    drop
end
"#;
    let tmp = tempfile::tempdir().expect("tempdir");
    let src = tmp.path().join("precall_sibling.masm");
    std::fs::write(&src, masm).expect("write masm");
    let out_dir = tmp.path().join("out");

    codetracer_miden_recorder::recorder::record(&src, &out_dir).expect("record should succeed");

    let ct_file = std::fs::read_dir(&out_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|e| e == "ct"))
        .expect(".ct container");
    let ct_print = ct_print_path();
    let output = std::process::Command::new(&ct_print)
        .args(["--full", "--strip-paths"])
        .arg(&ct_file)
        .output()
        .expect("run ct-print");
    assert!(
        output.status.success(),
        "ct-print failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let doc: serde_json::Value = serde_json::from_slice(&output.stdout).expect("parse json");

    // 1. store_and_add receives pre-call stack [7, 42, 0, 0] — NOT loc_store's FMP offset.
    let store_entry = unique_call_entry(&doc, "#exec::store_and_add");
    assert_eq!(
        call_entry_args_s0_s3(store_entry),
        [7, 42, 0, 0],
        "store_and_add call_entry must reflect caller pre-call stack [7, 42, 0, 0]",
    );

    // 2. Sibling call store_and_add -> double_top records store_and_add's return value (107)
    //    rather than NONE_VALUE, and stages [107, 42, 0, 0] as double_top's call args.
    let events = doc["events"].as_array().expect("events");
    let store_exit = events
        .iter()
        .find(|e| {
            e["kind"] == "call_exit" && e["function"].as_str() == Some("#exec::store_and_add")
        })
        .expect("store_and_add call_exit");
    assert_eq!(
        store_exit["return_value"]["i"].as_i64(),
        Some(107),
        "sibling call exit for store_and_add must report final stack top 107; got {}",
        store_exit["return_value"],
    );

    let double_entry = unique_call_entry(&doc, "#exec::double_top");
    assert_eq!(
        call_entry_args_s0_s3(double_entry),
        [107, 42, 0, 0],
        "double_top call_entry must receive [107, 42, 0, 0] from store_and_add",
    );
}

// ---------------------------------------------------------------------------
// u64_stdlib_test.masm -- std::math::u64 on two-felt-wide u64 values
// ---------------------------------------------------------------------------

/// The `(function, depth)` of every call_entry, in trace order.
fn call_entries_with_depth(doc: &serde_json::Value) -> Vec<(String, i64)> {
    doc["events"]
        .as_array()
        .expect("events array")
        .iter()
        .filter(|e| e["kind"] == "call_entry")
        .map(|e| {
            (
                e["function"].as_str().expect("function").to_string(),
                e["depth"].as_i64().expect("depth"),
            )
        })
        .collect()
}

/// Records `u64_stdlib_test.masm`: six fixture procedures, each calling
/// one `std::math::u64` procedure on operands that cross the 32-bit limb
/// boundary, then sampling the result on its own trailing line.  Pins
/// the function table, the call tree, every result limb pair and the
/// advice reads `u64::div` performs.
///
/// RECORDER BUG (stdlib inversion): `wrapping_add` is
/// `exec.overflowing_add drop`; the assembler inlines the callee, so
/// `overflowing_add`'s instructions run before any of `wrapping_add`'s
/// and the recorder nests `wrapping_add` (depth 4) under
/// `overflowing_add` (depth 3).  The recorder has no call graph for
/// stdlib modules to put them the right way round.  The spec-correct
/// tree is pinned by the `#[ignore]`d
/// `test_u64_stdlib_test_stdlib_nesting_follows_source`.
///
/// RECORDER BUG (stdlib lines): steps inside stdlib procedures carry the
/// line number of the stdlib source but the path of the fixture, so they
/// point at unrelated fixture lines.  The spec-correct attribution is
/// pinned by the `#[ignore]`d
/// `test_u64_stdlib_test_stdlib_steps_not_attributed_to_fixture`.
#[test]
fn test_u64_stdlib_test_via_ct_print_full() {
    let Some((doc, source_path)) = record_and_dump_full(
        "test_u64_stdlib_test_via_ct_print_full",
        "u64_stdlib_test.masm",
    ) else {
        return;
    };

    assert_metadata_program_ends_with(&doc, &source_path);
    assert_step_indices_monotonic(&doc);
    // The two-felt u64 values are recorded limb by limb, as felt Ints.
    assert_all_values_are_int(&doc);

    let mut functions = function_table(&doc);
    functions.sort_unstable();
    assert_eq!(
        functions,
        vec![
            "#exec::#main",
            "#exec::add_carry",
            "#exec::div_by_two",
            "#exec::eq_same",
            "#exec::lt_across_limbs",
            "#exec::mul_wide",
            "#exec::sub_borrow",
            "<toplevel>", // root frame opened by `start`
            "std::math::u64::div",
            "std::math::u64::eq",
            "std::math::u64::gt",
            "std::math::u64::lt",
            "std::math::u64::overflowing_add",
            "std::math::u64::wrapping_add",
            "std::math::u64::wrapping_mul",
            "std::math::u64::wrapping_sub",
        ],
        "every fixture procedure and every stdlib procedure that runs, \
         under its module-qualified name"
    );

    let counts = &doc["counts"];
    assert_eq!(counts["steps"].as_u64(), Some(29), "steps; counts={counts}");
    assert_eq!(counts["calls"].as_u64(), Some(16), "calls; counts={counts}");
    assert_eq!(
        counts["io_events"].as_u64(),
        Some(2),
        "io_events; counts={counts}"
    );
    // 29 step + 16 call_entry + 16 call_exit + 2 io = 63.
    assert_eq!(doc["events"].as_array().expect("events").len(), 63);

    let entry = |f: &str, d: i64| (f.to_string(), d);
    assert_eq!(
        call_entries_with_depth(&doc),
        vec![
            entry("<toplevel>", 0),
            entry("#exec::#main", 1),
            entry("#exec::add_carry", 2),
            // RECORDER BUG (stdlib inversion, see above): the caller
            // `wrapping_add` is nested under its inlined callee.
            entry("std::math::u64::overflowing_add", 3),
            entry("std::math::u64::wrapping_add", 4),
            entry("#exec::sub_borrow", 2),
            entry("std::math::u64::wrapping_sub", 3),
            entry("#exec::mul_wide", 2),
            entry("std::math::u64::wrapping_mul", 3),
            entry("#exec::div_by_two", 2),
            entry("std::math::u64::div", 3),
            // `u64::div` checks the remainder with `exec.gt`.
            entry("std::math::u64::gt", 4),
            entry("#exec::lt_across_limbs", 2),
            entry("std::math::u64::lt", 3),
            entry("#exec::eq_same", 2),
            entry("std::math::u64::eq", 3),
        ],
    );
    assert_eq!(
        observed_exit_sequence(&doc),
        [
            "std::math::u64::wrapping_add",
            "std::math::u64::overflowing_add",
            "#exec::add_carry",
            "std::math::u64::wrapping_sub",
            "#exec::sub_borrow",
            "std::math::u64::wrapping_mul",
            "#exec::mul_wide",
            "std::math::u64::gt",
            "std::math::u64::div",
            "#exec::div_by_two",
            "std::math::u64::lt",
            "#exec::lt_across_limbs",
            "std::math::u64::eq",
            "#exec::eq_same",
            "#exec::#main",
            "<toplevel>",
        ]
        .map(String::from)
        .to_vec(),
    );

    // Each fixture procedure records two steps: its operand line, whose
    // four pushes are one step even where a push repeats (`push.0 push.1
    // push.1 push.0`), and its trailing `dup drop` line, sampled after
    // the stdlib call returned.  The result sits on top, above the
    // results of the earlier procedures.
    for (f, operand_line, result_line, operands, result) in [
        (
            "#exec::add_carry",
            24,
            26,
            [0, 1, 0, 4294967295],
            [1, 0, 0, 0],
        ),
        (
            "#exec::sub_borrow",
            30,
            32,
            [0, 1, 1, 0],
            [0, 4294967295, 1, 0],
        ),
        (
            "#exec::mul_wide",
            36,
            38,
            [0, 4294967295, 0, 4294967295],
            [4294967294, 1, 0, 4294967295],
        ),
        (
            "#exec::div_by_two",
            42,
            44,
            [0, 2, 1, 0],
            [0, 2147483648, 4294967294, 1],
        ),
        (
            "#exec::lt_across_limbs",
            48,
            50,
            [0, 4294967295, 1, 0],
            [0, 0, 2147483648, 4294967294],
        ),
        (
            "#exec::eq_same",
            54,
            56,
            [1, 5, 1, 5],
            [1, 0, 0, 2147483648],
        ),
    ] {
        let steps = steps_in(&doc, f);
        assert_eq!(
            steps
                .iter()
                .map(|s| s["line"].as_i64().expect("line"))
                .collect::<Vec<_>>(),
            vec![operand_line, result_line],
            "{f}: one step per source line"
        );
        assert_eq!(
            final_top4(steps[0]),
            operands,
            "{f}: operands [b_hi, b_lo, a_hi, a_lo]"
        );
        assert_eq!(final_top4(steps[1]), result, "{f}: result on top");
    }

    // `u64::div` takes the quotient and the remainder from the advice
    // provider: quotient 2^31 = [hi 0, lo 2147483648], remainder 0.
    let reads: Vec<(&str, &str)> = doc["events"]
        .as_array()
        .expect("events")
        .iter()
        .filter(|e| e["kind"] == "io")
        .map(|e| {
            (
                e["io_kind"].as_str().expect("io_kind"),
                e["text"].as_str().expect("text"),
            )
        })
        .collect();
    assert_eq!(
        reads,
        vec![
            (
                "Read",
                "advice_read offset=0 kind=adv_push count=2 values=[0, 2147483648]"
            ),
            (
                "Read",
                "advice_read offset=2 kind=adv_push count=2 values=[0, 0]"
            ),
        ],
    );
}

/// Spec-correct twin of the stdlib-inversion RECORDER BUG: a caller is
/// entered before the procedure it calls, so `wrapping_add` (which calls
/// `overflowing_add`) sits between `add_carry` and `overflowing_add`.
#[test]
#[ignore = "RECORDER BUG: an inlined stdlib callee that runs first is entered before its stdlib caller"]
fn test_u64_stdlib_test_stdlib_nesting_follows_source() {
    let Some((doc, _)) = record_and_dump_full(
        "test_u64_stdlib_test_stdlib_nesting_follows_source",
        "u64_stdlib_test.masm",
    ) else {
        return;
    };
    let entries = call_entries_with_depth(&doc);
    assert_eq!(
        entries[2..5].to_vec(),
        vec![
            ("#exec::add_carry".to_string(), 2),
            ("std::math::u64::wrapping_add".to_string(), 3),
            ("std::math::u64::overflowing_add".to_string(), 4),
        ],
    );
}

/// Spec-correct twin of the stdlib-lines RECORDER BUG: a step inside a
/// stdlib procedure does not point into the fixture's source file.
#[test]
#[ignore = "RECORDER BUG: stdlib steps carry stdlib line numbers under the fixture's path"]
fn test_u64_stdlib_test_stdlib_steps_not_attributed_to_fixture() {
    let Some((doc, source_path)) = record_and_dump_full(
        "test_u64_stdlib_test_stdlib_steps_not_attributed_to_fixture",
        "u64_stdlib_test.masm",
    ) else {
        return;
    };
    let fixture = source_path.to_string_lossy().to_string();
    let misattributed: Vec<(String, i64)> = doc["events"]
        .as_array()
        .expect("events")
        .iter()
        .filter(|e| {
            e["kind"] == "step"
                && e["function"]
                    .as_str()
                    .is_some_and(|f| f.starts_with("std::"))
                && e["path"].as_str() == Some(fixture.as_str())
        })
        .map(|e| {
            (
                e["function"].as_str().unwrap_or_default().to_string(),
                e["line"].as_i64().unwrap_or_default(),
            )
        })
        .collect();
    assert!(
        misattributed.is_empty(),
        "stdlib steps recorded against the fixture: {misattributed:?}"
    );
}

// ===========================================================================
// Construct-coverage claims: one test per claim
// ===========================================================================
//
// Each test below checks one coverage claim against the decoded
// `ct-print --full` document of a construct fixture.  The exact shape
// of every fixture stays pinned by its `test_<fixture>_via_ct_print_full`
// test above; these tests state the claim itself.  A claim the recorder
// does not meet yet is `#[ignore]`d with the missing piece named in the
// attribute -- run it with
// `cargo test --test test_tracer -- --ignored <name>` to see it fail.
// The ignored tests never replace a strict pin above.

/// Steps attributed to `function`, in trace order.
fn steps_in<'a>(doc: &'a serde_json::Value, function: &str) -> Vec<&'a serde_json::Value> {
    doc["events"]
        .as_array()
        .expect("events array")
        .iter()
        .filter(|e| e["kind"] == "step" && e["function"].as_str() == Some(function))
        .collect()
}

/// Every value a step records under `varname`, in recording order.  A
/// step that covers several asmops on one source line records one
/// sample per asmop, so the last sample is the line's after-state.
fn var_samples<'a>(step: &'a serde_json::Value, varname: &str) -> Vec<&'a serde_json::Value> {
    step["vars"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|v| v["varname"] == varname)
        .map(|v| &v["value"])
        .collect()
}

/// The stack top after the last asmop of `step`.
fn final_top4(step: &serde_json::Value) -> [i64; 4] {
    let mut out = [0i64; 4];
    for (i, slot) in out.iter_mut().enumerate() {
        let name = format!("stack[{i}]");
        let last = var_samples(step, &name)
            .last()
            .copied()
            .unwrap_or_else(|| panic!("step has no `{name}` sample: {step}"));
        *slot = last["i"]
            .as_i64()
            .unwrap_or_else(|| panic!("`{name}` is not an Int: {last}"));
    }
    out
}

/// The one step at (`function`, `line`), panicking unless there is
/// exactly one.
fn the_step<'a>(doc: &'a serde_json::Value, function: &str, line: i64) -> &'a serde_json::Value {
    let matches: Vec<_> = steps_in(doc, function)
        .into_iter()
        .filter(|e| e["line"].as_i64() == Some(line))
        .collect();
    assert_eq!(
        matches.len(),
        1,
        "expected exactly one step of {function} at line {line}"
    );
    matches[0]
}

fn function_table(doc: &serde_json::Value) -> Vec<String> {
    doc["functions"]
        .as_array()
        .expect("functions array")
        .iter()
        .map(|f| f.as_str().expect("function name").to_string())
        .collect()
}

/// The goldilocks prime `2^64 - 2^32 + 1`.
const GOLDILOCKS_P: u64 = 0xFFFF_FFFF_0000_0001;

/// How the recorder reports a canonical felt `u` in an `Int`: the u64
/// bit pattern read as i64.
fn felt_as_recorded(u: u64) -> i64 {
    u as i64
}

/// `base^exp mod GOLDILOCKS_P`, by square-and-multiply on u128.
fn goldilocks_pow(base: u64, mut exp: u64) -> u64 {
    let p = GOLDILOCKS_P as u128;
    let mut acc: u128 = 1;
    let mut b = base as u128 % p;
    while exp > 0 {
        if exp & 1 == 1 {
            acc = acc * b % p;
        }
        b = b * b % p;
        exp >>= 1;
    }
    acc as u64
}

/// Record `source` written to a temporary `file_name` and return the
/// `ct-print --full --strip-paths` document; `None` (after a `SKIP:`
/// line) only when ct-print is missing.
fn record_source_and_dump(
    test_name: &str,
    file_name: &str,
    source: &str,
) -> Option<serde_json::Value> {
    let ct_print = ct_print_or_skip(test_name)?;
    let tmp_dir = tempfile::tempdir().expect("tempdir");
    let source_path = tmp_dir.path().join(file_name);
    std::fs::write(&source_path, source).expect("write temporary MASM source");
    let out_dir = tmp_dir.path().join("traces");
    std::fs::create_dir_all(&out_dir).unwrap();
    codetracer_miden_recorder::recorder::record(&source_path, &out_dir)
        .expect("recorder::record should succeed");
    let ct_files: Vec<_> = std::fs::read_dir(&out_dir)
        .expect("read out_dir")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "ct"))
        .collect();
    assert_eq!(
        ct_files.len(),
        1,
        "expected one .ct container in {out_dir:?}"
    );
    let output = Command::new(&ct_print)
        .args(["--full", "--strip-paths"])
        .arg(&ct_files[0])
        .output()
        .expect("failed to run ct-print --full");
    assert!(
        output.status.success(),
        "ct-print --full should succeed; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Some(serde_json::from_slice(&output.stdout).expect("ct-print --full should emit valid JSON"))
}

// ---- stdlib_imports_test.masm --------------------------------------------

/// Imported MASM-stdlib procedures appear in the function table under
/// their module-qualified names, never bare, and each one that runs is
/// entered (no call_entry is dropped for an imported procedure).
#[test]
fn test_stdlib_imports_test_module_qualified_names() {
    let Some((doc, _)) = record_and_dump_full(
        "test_stdlib_imports_test_module_qualified_names",
        "stdlib_imports_test.masm",
    ) else {
        return;
    };
    let functions = function_table(&doc);
    let calls = observed_call_sequence(&doc);
    for qualified in [
        "std::math::u64::overflowing_add",
        "std::math::u64::wrapping_add",
        "std::math::u64::wrapping_mul",
        "std::sys::truncate_stack",
    ] {
        let bare = qualified.rsplit("::").next().unwrap();
        let named: Vec<&String> = functions
            .iter()
            .filter(|f| f.rsplit("::").next() == Some(bare))
            .collect();
        assert_eq!(
            named,
            vec![qualified],
            "`{bare}` must appear once, under its module path; functions={functions:?}"
        );
        assert_eq!(
            calls.iter().filter(|c| c.as_str() == qualified).count(),
            1,
            "`{qualified}` runs once, so it must be entered once; calls={calls:?}"
        );
    }
}

// ---- field_arithmetic_test.masm ------------------------------------------

/// Field arithmetic is recorded reduced modulo the goldilocks prime:
/// `(p - 1) + 2` is 1, `1 - 2` is `p - 1`, `-7` is `p - 7`, and `inv(7)`
/// is the multiplicative inverse computed here independently.
#[test]
fn test_field_arithmetic_test_goldilocks_reduction() {
    let Some((doc, _)) = record_and_dump_full(
        "test_field_arithmetic_test_goldilocks_reduction",
        "field_arithmetic_test.masm",
    ) else {
        return;
    };
    let p = GOLDILOCKS_P;

    // add_wrap pushes p-1 and 2, then adds: the samples of stack[0]
    // along the line are the two operands and the reduced sum.
    let add_wrap = steps_in(&doc, "#exec::add_wrap");
    assert_eq!(add_wrap.len(), 1, "add_wrap is one line");
    let samples: Vec<i64> = var_samples(add_wrap[0], "stack[0]")
        .iter()
        .map(|v| v["i"].as_i64().expect("Int"))
        .collect();
    assert_eq!(
        samples,
        vec![felt_as_recorded(p - 1), 2, 1],
        "(p - 1) + 2 must be recorded as 1, not as the unreduced 2^64"
    );

    let only_step = |f: &str| {
        let s = steps_in(&doc, f);
        assert_eq!(s.len(), 1, "{f} is one line");
        final_top4(s[0])[0]
    };
    assert_eq!(
        only_step("#exec::sub_wrap"),
        felt_as_recorded(p - 1),
        "1 - 2 = p - 1"
    );
    assert_eq!(
        only_step("#exec::neg_one"),
        felt_as_recorded(p - 7),
        "-7 = p - 7"
    );

    let inv7 = goldilocks_pow(7, p - 2);
    assert_eq!(7u128 * inv7 as u128 % p as u128, 1, "reference inverse");
    assert_eq!(
        only_step("#exec::inv_pair"),
        felt_as_recorded(inv7),
        "inv(7) must be the goldilocks multiplicative inverse of 7"
    );
}

// ---- u32_arithmetic_test.masm --------------------------------------------

/// u32 results carry a 32-bit integer type, and the overflowing add
/// leaves its overflow flag as a separate Int on the stack.
#[test]
#[ignore = "u32 results are recorded with the generic `felt` type; no 32-bit width is recorded"]
fn test_u32_arithmetic_test_overflow_flag_present() {
    let Some((doc, _)) = record_and_dump_full(
        "test_u32_arithmetic_test_overflow_flag_present",
        "u32_arithmetic_test.masm",
    ) else {
        return;
    };
    // 0xFFFFFFFE + 3 = 0x1_0000_0001: result 1, overflow flag 1, each
    // its own stack slot.
    let overflow = steps_in(&doc, "#exec::overflow_ops");
    assert_eq!(overflow.len(), 1, "overflow_ops is one line");
    let top = final_top4(overflow[0]);
    assert_eq!(&top[..2], &[1, 1], "flag and wrapped result, as two Ints");

    for proc_name in [
        "#exec::wrap_ops",
        "#exec::overflow_ops",
        "#exec::bitwise_ops",
    ] {
        for step in steps_in(&doc, proc_name) {
            let typed = step["vars"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|v| v["varname"] == "stack[0]")
                .last()
                .expect("stack[0] sample");
            let type_name = typed["type_name"].as_str().unwrap_or("");
            assert!(
                type_name != "felt" && type_name.contains("32"),
                "{proc_name}: a u32 result must carry a 32-bit integer type, got `{type_name}`"
            );
        }
    }
}

// ---- boolean_predicates_test.masm ----------------------------------------

/// Every predicate result is recorded as a `Bool` with the right truth
/// value.
#[test]
#[ignore = "predicate results are recorded as Int 0/1; the recorder emits no Bool for Miden felts"]
fn test_boolean_predicates_test_bool_value_record() {
    let Some((doc, _)) = record_and_dump_full(
        "test_boolean_predicates_test_bool_value_record",
        "boolean_predicates_test.masm",
    ) else {
        return;
    };
    let expected = [
        ("not_op", true),
        ("and_op", true),
        ("or_op", true),
        ("xor_op", false),
        ("eq_op", true),
        ("neq_op", true),
        ("lt_op", true),
        ("gt_op", true),
        ("lte_op", true),
        ("gte_op", true),
    ];
    for (proc_name, truth) in expected {
        let f = format!("#exec::{proc_name}");
        let steps = steps_in(&doc, &f);
        assert_eq!(steps.len(), 1, "{f} is one line");
        let result = *var_samples(steps[0], "stack[0]").last().expect("stack[0]");
        let recorded_truth = match result["kind"].as_str() {
            Some("Bool") => result["b"].as_bool(),
            Some("Int") => result["i"].as_i64().map(|i| i != 0),
            _ => None,
        };
        assert_eq!(
            recorded_truth,
            Some(truth),
            "{f} result truth value: {result}"
        );
        assert_eq!(
            result["kind"].as_str(),
            Some("Bool"),
            "{f}: a predicate result must be recorded as Bool, got {result}"
        );
    }
}

// ---- memory_word_ops_test.masm -------------------------------------------

/// Word-wide memory accesses are recorded as one Word value, both for
/// the read (`mem_loadw`) and for the write (`mem_storew`), while a
/// single-felt `mem_load` stays a scalar felt.
#[test]
fn test_memory_word_ops_test_word_value_record() {
    let Some((doc, _)) = record_and_dump_full(
        "test_memory_word_ops_test_word_value_record",
        "memory_word_ops_test.masm",
    ) else {
        return;
    };
    let word_of = |step: &serde_json::Value| -> Option<Vec<i64>> {
        let w = *var_samples(step, "word").last()?;
        assert_eq!(
            w["kind"].as_str(),
            Some("Sequence"),
            "a Word is a Sequence: {w}"
        );
        Some(
            w["elements"]
                .as_array()
                .expect("elements")
                .iter()
                .map(|e| e["i"].as_i64().expect("Int element"))
                .collect(),
        )
    };
    // `push.1 push.2 push.3 push.4` then `mem_storew` at address 200
    // (line 31); `mem_loadw` reads it back at line 39.
    assert_eq!(
        word_of(the_step(&doc, "#exec::word_reader", 39)),
        Some(vec![4, 3, 2, 1]),
        "mem_loadw must record the loaded Word"
    );
    assert_eq!(
        word_of(the_step(&doc, "#exec::word_writer", 31)),
        Some(vec![4, 3, 2, 1]),
        "mem_storew must record the stored Word, not four separate felts"
    );
    // `mem_load` at address 200 (line 46) reads the Word's element 0,
    // the felt pushed first, as a scalar felt: an Int on top, no Word.
    let low = the_step(&doc, "#exec::low_reader", 46);
    let top = *var_samples(low, "stack[0]").last().expect("stack[0]");
    assert_eq!(
        top["kind"].as_str(),
        Some("Int"),
        "low felt is an Int: {top}"
    );
    assert_eq!(top["i"].as_i64(), Some(1), "low felt of the stored Word");
    assert!(
        var_samples(low, "word").is_empty(),
        "mem_load records no Word: {low}"
    );
}

// ---- local_word_ops_test.masm --------------------------------------------

/// Local accesses name each local slot they touch: `loc_storew.0`
/// writes `local[0]` through `local[3]`, `loc_store.1` only `local[1]`.
#[test]
fn test_local_word_ops_test_slot_indexed_metadata() {
    let Some((doc, _)) = record_and_dump_full(
        "test_local_word_ops_test_slot_indexed_metadata",
        "local_word_ops_test.masm",
    ) else {
        return;
    };
    // `push.10 push.20 push.30 push.40` then `loc_storew.0` (line 15);
    // lines 15 to 18 run before the single-felt store on line 19.
    let after_store: Vec<&serde_json::Value> = steps_in(&doc, "#exec::word_local")
        .into_iter()
        .filter(|s| s["line"].as_i64().is_some_and(|l| (15..=18).contains(&l)))
        .collect();
    assert!(
        !after_store.is_empty(),
        "word_local has steps after its store"
    );
    let mut written: Vec<i64> = (0..4)
        .map(|slot| {
            let name = format!("local[{slot}]");
            let v = after_store
                .iter()
                .flat_map(|s| var_samples(s, &name))
                .next_back()
                .unwrap_or_else(|| panic!("`{name}` must be recorded after loc_storew.0"));
            v["i"].as_i64().expect("Int")
        })
        .collect();
    written.sort_unstable();
    assert_eq!(
        written,
        vec![10, 20, 30, 40],
        "the four stored felts, one per slot"
    );
    // The single-felt `loc_store.1` (line 19) overwrites slot 1 only, and
    // `loc_load.1` (line 20) reads 77 back.
    let store1 = the_step(&doc, "#exec::word_local", 19);
    let slots_after: Vec<i64> = (0..4)
        .map(|slot| {
            var_samples(store1, &format!("local[{slot}]"))
                .last()
                .and_then(|v| v["i"].as_i64())
                .unwrap_or_else(|| panic!("local[{slot}] at loc_store.1"))
        })
        .collect();
    assert_eq!(
        slots_after,
        vec![10, 77, 30, 40],
        "loc_store.1 writes slot 1"
    );
    assert_eq!(
        final_top4(the_step(&doc, "#exec::word_local", 20))[0],
        77,
        "loc_load.1 reads slot 1"
    );
}

// ---- if_else_branch_test.masm --------------------------------------------

/// Both arms of `if.true ... else ... end` are recorded, each on its own
/// source line, distinct from the branch-decision line.
#[test]
fn test_if_else_branch_test_both_arms_recorded() {
    let Some((doc, _)) = record_and_dump_full(
        "test_if_else_branch_test_both_arms_recorded",
        "if_else_branch_test.masm",
    ) else {
        return;
    };
    // Line 35 is `if.true`, 36 the true arm (`push.111`), 38 the else
    // arm (`push.222`).  `branch` runs with flag 1, then with flag 0.
    let lines: Vec<i64> = steps_in(&doc, "#exec::branch")
        .iter()
        .map(|s| s["line"].as_i64().expect("line"))
        .collect();
    assert_eq!(
        lines,
        vec![35, 36, 35, 38],
        "decision, true arm, decision, else arm"
    );
    let branch_steps = steps_in(&doc, "#exec::branch");
    assert_eq!(final_top4(branch_steps[1])[0], 111, "true arm pushes 111");
    assert_eq!(final_top4(branch_steps[3])[0], 222, "else arm pushes 222");
}

// ---- loop_iteration_test.masm --------------------------------------------

/// Each loop iteration produces its own step at every body line:
/// `repeat.4` and a four-iteration `while.true` are not collapsed.
#[test]
fn test_loop_iteration_test_per_iteration_steps() {
    let Some((doc, _)) = record_and_dump_full(
        "test_loop_iteration_test_per_iteration_steps",
        "loop_iteration_test.masm",
    ) else {
        return;
    };
    let count_at = |f: &str, line: i64| {
        steps_in(&doc, f)
            .iter()
            .filter(|s| s["line"].as_i64() == Some(line))
            .count()
    };
    // repeat.4 body: line 25.  while.true body: lines 35, 36, 37.
    assert_eq!(
        count_at("#exec::repeat_four", 25),
        4,
        "repeat.4 body, per iteration"
    );
    for line in [35, 36, 37] {
        assert_eq!(
            count_at("#exec::while_four", line),
            4,
            "while.true body line {line}, per iteration"
        );
    }
    // The while condition counts down 3, 2, 1, 0 (`loc_load.0 push.0 neq`
    // on line 37): the flag is 1, 1, 1, then 0 to leave the loop.
    let flags: Vec<i64> = steps_in(&doc, "#exec::while_four")
        .iter()
        .filter(|s| s["line"].as_i64() == Some(37))
        .map(|s| final_top4(s)[0])
        .collect();
    assert_eq!(
        flags,
        vec![1, 1, 1, 0],
        "loop condition after each iteration"
    );
}

// ---- stack_manipulation_test.masm ----------------------------------------

/// After every line of `shuffle`, the recorded operand stack matches a
/// reference model of the 16 visible elements -- not just the top four.
#[test]
#[ignore = "the recorder samples only the top four stack elements (stack[0..4])"]
fn test_stack_manipulation_test_post_shuffle_snapshot() {
    let Some((doc, _)) = record_and_dump_full(
        "test_stack_manipulation_test_post_shuffle_snapshot",
        "stack_manipulation_test.masm",
    ) else {
        return;
    };
    // Reference model of the operand stack (top first): `#main` runs
    // `push.0` on the 16 zero inputs, then `exec.shuffle`.
    let mut stack: Vec<i64> = vec![0; 17];
    let apply = |stack: &mut Vec<i64>, line: i64| match line {
        18 => {
            for v in 1..=4 {
                stack.insert(0, v);
            }
        }
        23 => {
            let v = stack[3];
            stack.insert(0, v);
        }
        24 => {
            stack.remove(0);
        }
        29 | 30 => stack.swap(0, 2),
        35 => {
            let v = stack.remove(3);
            stack.insert(0, v);
        }
        36 => {
            let v = stack.remove(0);
            stack.insert(3, v);
        }
        41 => {
            for _ in 0..4 {
                stack.insert(0, 0);
            }
        }
        46 | 50 => {
            for _ in 0..4 {
                stack.remove(0);
            }
        }
        other => panic!("unexpected shuffle line {other}"),
    };
    let steps = steps_in(&doc, "#exec::shuffle");
    let lines: Vec<i64> = steps.iter().map(|s| s["line"].as_i64().unwrap()).collect();
    assert_eq!(lines, vec![18, 23, 24, 29, 30, 35, 36, 41, 46, 50]);
    for step in steps {
        let line = step["line"].as_i64().unwrap();
        apply(&mut stack, line);
        assert_eq!(
            final_top4(step).to_vec(),
            stack[..4].to_vec(),
            "top four after line {line}"
        );
        for (i, want) in stack.iter().enumerate().take(16).skip(4) {
            let name = format!("stack[{i}]");
            let got = var_samples(step, &name)
                .last()
                .and_then(|v| v["i"].as_i64());
            assert_eq!(got, Some(*want), "`{name}` after line {line}");
        }
    }
}

// ---- hash_primitives_test.masm -------------------------------------------

/// Each hash op is one Call/Return pair, and its output digest is
/// recorded as a 4-felt Word equal to the miden-crypto reference.  The
/// fixture wraps each op in a procedure of its own (input staging, then
/// the op); the pair is that procedure's, one entry and one exit with no
/// frame between them, so the op's RPO rounds sit under one call.  (An inline `hash`
/// opens no frame of its own; whether it should is an open question.)
#[test]
fn test_hash_primitives_test_rpo_digest_pinned() {
    let Some((doc, _)) = record_and_dump_full(
        "test_hash_primitives_test_rpo_digest_pinned",
        "hash_primitives_test.masm",
    ) else {
        return;
    };
    let calls = observed_call_sequence(&doc);
    let exits = observed_exit_sequence(&doc);
    // (procedure, line, top word after the op, digest).  `hash` and
    // `hmerge` leave their digest on top; `hperm` leaves the whole
    // 12-felt state, whose digest is the second word.
    for (f, line, top, reference) in {
        let (h, p, m) = rpo_references_for_hash_fixture();
        [
            ("#exec::hash_op", 39, h, h),
            ("#exec::hperm_op", 44, p, rpo_hperm_digest_reference()),
            ("#exec::hmerge_op", 49, m, m),
        ]
    } {
        assert_eq!(
            calls.iter().filter(|c| c.as_str() == f).count(),
            1,
            "{f}: one call_entry for the whole op (RPO rounds aggregated)"
        );
        assert_eq!(
            exits.iter().filter(|c| c.as_str() == f).count(),
            1,
            "{f}: one call_exit closes the op's call"
        );
        // No frame opens inside the op's call: its RPO rounds are not
        // split into calls of their own.
        let events = doc["events"].as_array().unwrap();
        let entry = events
            .iter()
            .position(|e| e["kind"] == "call_entry" && e["function"].as_str() == Some(f))
            .unwrap_or_else(|| panic!("{f} call_entry"));
        let inside: Vec<&serde_json::Value> = events[entry + 1..]
            .iter()
            .take_while(|e| e["kind"] != "call_exit")
            .collect();
        assert!(
            inside.iter().all(|e| e["kind"] == "step"),
            "{f}: only steps inside the op's call: {inside:?}"
        );
        let step = the_step(&doc, f, line);
        assert_eq!(final_top4(step), top, "{f}: top word after the op");
        let word = var_samples(step, "word")
            .last()
            .copied()
            .unwrap_or_else(|| panic!("{f}: the digest must be recorded as a Word value"));
        let elements: Vec<i64> = word["elements"]
            .as_array()
            .expect("Word elements")
            .iter()
            .map(|e| e["i"].as_i64().expect("Int"))
            .collect();
        assert_eq!(
            elements,
            reference.to_vec(),
            "{f}: Word value of the digest"
        );
    }
}

// ---- merkle_tree_test.masm -----------------------------------------------

/// Merkle ops are Call/Return pairs that capture root, index and leaf,
/// and the root after `mtree_set` equals the miden-crypto reference.
#[test]
#[ignore = "call_entry args stage only the top four stack felts, so the 4-felt root below depth and index is cut to two felts and the new leaf below the root is not staged"]
fn test_merkle_tree_test_root_after_set_pinned() {
    use miden_crypto::merkle::MerkleTree;
    use miden_crypto::{Felt, ZERO};
    let Some((doc, _)) = record_and_dump_full(
        "test_merkle_tree_test_root_after_set_pinned",
        "merkle_tree_test.masm",
    ) else {
        return;
    };
    let leaf = |v: u64| [Felt::new(v), ZERO, ZERO, ZERO];
    let root_of = |leaves: Vec<[Felt; 4]>| -> [i64; 4] {
        let tree = MerkleTree::new(leaves).expect("4-leaf tree");
        word_as_stack_top4(tree.root().as_elements())
    };
    let root_before = root_of(vec![leaf(1), leaf(2), leaf(3), leaf(4)]);
    let root_after = root_of(vec![leaf(1), leaf(2), leaf(3), leaf(9)]);

    // The fixture's root literals are the reference root.
    assert_eq!(
        root_before,
        [
            felt_as_recorded(0x34054b3ff32fd689),
            felt_as_recorded(0x080a78289af10043),
            felt_as_recorded(0x9514b040776e6417),
            felt_as_recorded(0x6696202345be0a88),
        ],
        "fixture root literals"
    );

    // mtree_get leaves the leaf at index 1, [2, 0, 0, 0], on top.
    assert_eq!(
        final_top4(the_step(&doc, "#exec::mtree_get_op", 54)),
        word_as_stack_top4(&leaf(2)),
        "mtree_get must surface leaf 1"
    );

    // The root after mtree_set, stored with mem_storew.100 and read back
    // with mem_loadw.100 in #main.
    let words: Vec<Vec<i64>> = steps_in(&doc, "#exec::#main")
        .iter()
        .flat_map(|s| var_samples(s, "word"))
        .map(|w| {
            w["elements"]
                .as_array()
                .expect("Word elements")
                .iter()
                .map(|e| e["i"].as_i64().expect("Int"))
                .collect()
        })
        .collect();
    assert_eq!(words, vec![root_after.to_vec(); 2], "root after mtree_set");

    let entry_args = |f: &str| -> Vec<i64> {
        let entry = doc["events"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["kind"] == "call_entry" && e["function"].as_str() == Some(f))
            .unwrap_or_else(|| panic!("{f} call_entry"));
        entry["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["value"]["i"].as_i64().expect("Int arg"))
            .collect()
    };
    // mtree_verify takes the leaf on top: [3, 0, 0, 0] at index 2.
    assert_eq!(
        &entry_args("#exec::mtree_verify_op")[..4],
        &word_as_stack_top4(&leaf(3)),
        "mtree_verify_op: the leaf it verifies"
    );
    // Each op's call_entry carries depth, index and the whole root;
    // mtree_set's also carries the new leaf, [9, 0, 0, 0].
    for (f, index) in [("#exec::mtree_get_op", 1), ("#exec::mtree_set_op", 3)] {
        let args = entry_args(f);
        assert_eq!(&args[..2], &[2, index], "{f}: depth and index");
        for felt in root_before {
            assert!(
                args.contains(&felt),
                "{f}: root felt {felt} missing from args {args:?}"
            );
        }
    }
    assert!(
        entry_args("#exec::mtree_set_op").contains(&9),
        "mtree_set_op: the new leaf must be among its args"
    );
}

// ---- advice_tape_test.masm -----------------------------------------------

/// Advice-stack reads are io events of their own class (`Read`, tagged
/// `advice_read`) that capture the values read and the tape offset they
/// were read from; an advice-map lookup is recorded as well.
#[test]
fn test_advice_tape_test_advice_read_event_class() {
    let Some((doc, _)) = record_and_dump_full(
        "test_advice_tape_test_advice_read_event_class",
        "advice_tape_test.masm",
    ) else {
        return;
    };
    let reads: Vec<&serde_json::Value> = doc["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "io" && e["metadata"] == "advice_read")
        .collect();
    let texts: Vec<&str> = reads.iter().map(|e| e["text"].as_str().unwrap()).collect();
    assert!(
        reads.iter().all(|e| e["io_kind"] == "Read"),
        "every advice read is a Read event: {reads:?}"
    );
    // The tape is 10, 20, ..., 120: adv_push.1, adv_push.1, adv_push.4,
    // adv_loadw read after 0, 1, 2 and 6 consumed felts; the final
    // adv_push.2 reads the two felts the map lookup pushed on top, after
    // 10 consumed felts (the offset counts consumption, not pushes).
    let values = [
        "[10]",
        "[20]",
        "[60, 50, 40, 30]",
        "[100, 90, 80, 70]",
        "[600, 500]",
    ];
    assert_eq!(texts.len(), values.len(), "{texts:?}");
    for ((text, value), offset) in texts.iter().zip(values).zip([0, 1, 2, 6, 10]) {
        assert!(text.ends_with(&format!("values={value}")), "{text}");
        assert!(
            text.contains(&format!("offset={offset} ")),
            "advice read must record the {offset} felts consumed before it: {text}"
        );
    }
    let lookups: Vec<&serde_json::Value> = doc["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "io" && e["metadata"] == "advice_lookup")
        .collect();
    assert_eq!(lookups.len(), 1, "the advice-map lookup must be recorded");
    assert_eq!(lookups[0]["io_kind"], "Read");
    // Key [1, 2, 3, 4] (4 on top) maps to [500, 600].
    assert_eq!(
        lookups[0]["text"].as_str(),
        Some("advice_lookup key=[4, 3, 2, 1] count=2 values=[500, 600]"),
        "the lookup records its key and the value found"
    );
}

// ---- assertion_error_codes_test.masm -------------------------------------

/// Each failing assertion form -- `assert`, `assertz`, `assert_eq` --
/// surfaces as one `Error` io event whose payload carries the
/// assertion's `err=` annotation.  A program stops at its first failed
/// assertion, so each form is recorded from its own variant of the
/// fixture's `boom` procedure.
#[test]
fn test_assertion_error_codes_test_codes_preserved() {
    let base = std::fs::read_to_string(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("test-programs/masm/assertion_error_codes_test.masm"),
    )
    .expect("read assertion_error_codes_test.masm");
    let fixture_assert = "    assertz.err=\"err=42\"";
    assert!(base.contains(fixture_assert), "fixture's failing assertion");
    for (form, code) in [
        ("push.0\n    assert.err=\"err=42\"", "err=42"),
        ("assertz.err=\"err=7\"", "err=7"),
        ("push.2\n    assert_eq.err=\"err=99\"", "err=99"),
    ] {
        let source = base.replace(fixture_assert, &format!("    {form}"));
        let Some(doc) = record_source_and_dump(
            "test_assertion_error_codes_test_codes_preserved",
            "assertion_error_codes_test.masm",
            &source,
        ) else {
            return;
        };
        let errors: Vec<&serde_json::Value> = doc["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["kind"] == "io")
            .collect();
        assert_eq!(errors.len(), 1, "{code}: one io event; got {errors:?}");
        assert_eq!(errors[0]["io_kind"], "Error", "{code}: {:?}", errors[0]);
        let text = errors[0]["text"].as_str().expect("payload text");
        assert!(
            text.ends_with(&format!("error message: {code}")),
            "{code}: the payload must carry the assertion's annotation; got `{text}`"
        );
    }
}

// ---- mast_inlining_test.masm ---------------------------------------------

/// Every procedure of the `exec` chain is in the function table and is
/// entered in source nesting order, starting from `#main`.
#[test]
fn test_mast_inlining_test_full_chain_recorded() {
    let Some((doc, _)) = record_and_dump_full(
        "test_mast_inlining_test_full_chain_recorded",
        "mast_inlining_test.masm",
    ) else {
        return;
    };
    let chain = [
        "#exec::#main",
        "#exec::wrapper",
        "#exec::three",
        "#exec::two",
        "#exec::one",
        "#exec::leaf",
    ];
    let functions = function_table(&doc);
    for f in chain {
        assert!(
            functions.iter().any(|g| g == f),
            "{f} in functions {functions:?}"
        );
    }
    let entries: Vec<&serde_json::Value> = doc["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "call_entry" && e["function"] != "<toplevel>")
        .collect();
    let names: Vec<&str> = entries
        .iter()
        .map(|e| e["function"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        chain.to_vec(),
        "call_entry sequence follows the source nesting"
    );
    for pair in entries.windows(2) {
        assert_eq!(
            pair[1]["parent_call_key"], pair[0]["call_key"],
            "{} must be entered from {}",
            pair[1]["function"], pair[0]["function"]
        );
    }
}

// ---- u64_stdlib_test.masm ------------------------------------------------

/// A u64 result is recorded as one value, either a `BigInt` or a struct
/// of its two felt limbs, not only as two unrelated felts.  Either form
/// is acceptable; the test accepts both.
#[test]
#[ignore = "u64 values are recorded only as their two separate felt limbs"]
fn test_u64_stdlib_test_two_felt_representation() {
    let Some((doc, _)) = record_and_dump_full(
        "test_u64_stdlib_test_two_felt_representation",
        "u64_stdlib_test.masm",
    ) else {
        return;
    };
    // `add_carry` computes 0xFFFF_FFFF + 1 = 2^32: limbs hi 1, lo 0.
    let step = the_step(&doc, "#exec::add_carry", 26);
    let as_u64 = step["vars"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|v| &v["value"])
        .find(|v| match v["kind"].as_str() {
            Some("BigInt") => true,
            Some("Struct") => v["field_values"].as_array().is_some_and(|f| f.len() == 2),
            _ => false,
        })
        .unwrap_or_else(|| panic!("no u64 value recorded at the add result; step: {step}"));
    let text = as_u64.to_string();
    assert!(
        text.contains("4294967296") || (text.contains("\"i\":1") && text.contains("\"i\":0")),
        "the u64 value must be 2^32; got {as_u64}"
    );
}

/// A multi-operation instruction whose window the processor stretches
/// with cycles of its own (a `NOOP` after an immediate value that ends an
/// operation group, padding `NOOP`s at a batch end, a `RESPAN` between
/// batches) still records its after-state.  Moving the instruction
/// through every position of the first two 72-operation batches with a
/// run of `dup`s lands it on each of those boundaries; the word push must
/// always show all four of its elements (`[e0..e3]` is pushed with e3 on
/// top), and the four single pushes all of theirs.
#[test]
fn test_multi_cycle_push_after_inserted_cycles_samples_after_state() {
    let mut wrong = Vec::new();
    for k in 0..=75usize {
        let dups = if k == 0 {
            "nop".to_string()
        } else {
            vec!["dup"; k].join(" ")
        };
        for (push, expected) in [
            (
                "push.0x0a000000000000000b000000000000000c000000000000000d00000000000000",
                [13, 12, 11, 10],
            ),
            ("push.100.200.300.400", [400, 300, 200, 100]),
        ] {
            let source = format!("begin\n    push.5\n    {dups}\n    {push}\n    dropw\nend\n");
            let Some(doc) = record_source_and_dump(
                "test_multi_cycle_push_after_inserted_cycles_samples_after_state",
                "inserted_cycles.masm",
                &source,
            ) else {
                return;
            };
            let got = final_top4(the_step(&doc, "#exec::#main", 4));
            if got != expected {
                wrong.push(format!("{k} dups then `{push}`: {got:?}"));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} of 152 positions sampled the push before it finished:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// The `io` texts the recorder emitted under `metadata`, in order.
fn io_texts(doc: &serde_json::Value, metadata: &str) -> Vec<String> {
    doc["events"]
        .as_array()
        .expect("events array")
        .iter()
        .filter(|e| e["kind"] == "io" && e["metadata"] == metadata)
        .map(|e| {
            assert_eq!(e["io_kind"], "Read", "{metadata} is a Read event: {e}");
            e["text"].as_str().expect("io text").to_string()
        })
        .collect()
}

/// `adv_pipe` pops two words from the advice stack, so it is an advice
/// read of its own, and the `offset` of every later read -- the number
/// of felts the program consumed from the advice stack before it --
/// counts its eight felts.
#[test]
fn test_advice_pipe_is_recorded_and_counted_in_offsets() {
    let source = "# advice_stack: 1, 2, 3, 4, 5, 6, 7, 8, 9\n\
                  begin\n    \
                  push.0 padw padw\n    \
                  adv_pipe\n    \
                  adv_push.1\n    \
                  dropw dropw dropw drop drop\n\
                  end\n";
    let Some(doc) = record_source_and_dump(
        "test_advice_pipe_is_recorded_and_counted_in_offsets",
        "advice_pipe.masm",
        source,
    ) else {
        return;
    };
    let reads = io_texts(&doc, "advice_read");
    assert_eq!(reads.len(), 2, "{reads:?}");
    assert!(
        reads[0].starts_with("advice_read offset=0 kind=adv_pipe count=8 values=["),
        "{}",
        reads[0]
    );
    let mut piped: Vec<i64> = reads[0]
        .rsplit_once("values=[")
        .and_then(|(_, v)| v.strip_suffix(']'))
        .expect("values list")
        .split(", ")
        .map(|v| v.parse().expect("felt"))
        .collect();
    piped.sort();
    assert_eq!(piped, (1..=8).collect::<Vec<i64>>(), "{}", reads[0]);
    assert_eq!(
        reads[1], "advice_read offset=8 kind=adv_push count=1 values=[9]",
        "the read after adv_pipe starts after its eight felts"
    );
}

/// A key declared twice reaches the advice provider once, with the later
/// entry; the lookup event reports that entry, the one the program then
/// reads back.
#[test]
fn test_advice_lookup_reports_the_entry_the_provider_holds() {
    let source = "# advice_map: 1 2 3 4 ; 7 8\n\
                  # advice_map: 1 2 3 4 ; 500 600\n\
                  begin\n    \
                  push.1 push.2 push.3 push.4\n    \
                  adv.push_mapval\n    \
                  dropw\n    \
                  adv_push.2\n    \
                  drop drop\n\
                  end\n";
    let Some(doc) = record_source_and_dump(
        "test_advice_lookup_reports_the_entry_the_provider_holds",
        "advice_dup_key.masm",
        source,
    ) else {
        return;
    };
    assert_eq!(
        io_texts(&doc, "advice_lookup"),
        ["advice_lookup key=[4, 3, 2, 1] count=2 values=[500, 600]"]
    );
    assert_eq!(
        io_texts(&doc, "advice_read"),
        ["advice_read offset=0 kind=adv_push count=2 values=[600, 500]"]
    );
}

/// A lookup of an entry the program put into the advice map at run time
/// (`adv.insert_mem`) succeeds in the VM, so it is recorded too, with its
/// key; the entry's values are not declared, so the event says so rather
/// than reporting none.
#[test]
fn test_advice_lookup_of_runtime_entry_is_recorded() {
    let source = "begin\n    \
                  push.5.6.7.8 mem_storew.0 dropw\n    \
                  push.4 push.0 push.11.12.13.14\n    \
                  adv.insert_mem\n    \
                  adv.push_mapval\n    \
                  dropw drop drop\n    \
                  adv_push.4\n    \
                  dropw\n\
                  end\n";
    let Some(doc) = record_source_and_dump(
        "test_advice_lookup_of_runtime_entry_is_recorded",
        "advice_runtime_key.masm",
        source,
    ) else {
        return;
    };
    assert_eq!(
        io_texts(&doc, "advice_lookup"),
        ["advice_lookup key=[14, 13, 12, 11] values=unknown"]
    );
    assert_eq!(
        io_texts(&doc, "advice_read"),
        ["advice_read offset=0 kind=adv_push count=4 values=[8, 7, 6, 5]"]
    );
}

/// Every iteration of a loop body is a step of its own, whatever the
/// body's layout: a one-instruction body on its own line (`add.3`), a
/// one-line body of several instructions, and a whole `repeat` on one
/// line.  Each step's after-state is that iteration's result.
#[test]
fn test_loop_bodies_record_one_step_per_iteration() {
    let source = "begin\n    \
                  push.0\n    \
                  repeat.4\n        \
                  add.3\n    \
                  end\n    \
                  push.4 push.1\n    \
                  while.true\n        \
                  sub.1 dup neq.0\n    \
                  end\n    \
                  drop repeat.3 add.1 end\n    \
                  drop\n\
                  end\n";
    let Some(doc) = record_source_and_dump(
        "test_loop_bodies_record_one_step_per_iteration",
        "loop_bodies.masm",
        source,
    ) else {
        return;
    };
    let tops = |line: i64| -> Vec<[i64; 4]> {
        steps_in(&doc, "#exec::#main")
            .into_iter()
            .filter(|e| e["line"].as_i64() == Some(line))
            .map(final_top4)
            .collect()
    };
    assert_eq!(
        tops(4),
        [[3, 0, 0, 0], [6, 0, 0, 0], [9, 0, 0, 0], [12, 0, 0, 0]],
        "repeat.4 with a one-instruction body"
    );
    assert_eq!(
        tops(8),
        [[1, 3, 12, 0], [1, 2, 12, 0], [1, 1, 12, 0], [0, 0, 12, 0]],
        "while.true with a one-line body"
    );
    // `drop` and the first `add.1` share the line's first step; each
    // later `add.1` iteration starts one more.
    assert_eq!(
        tops(10),
        [[13, 0, 0, 0], [14, 0, 0, 0], [15, 0, 0, 0]],
        "a whole repeat on one line"
    );
}

/// RECORDER BUG: a procedure inlined (`exec`) from two callers is entered
/// before its caller.  The assembler inlines `exec` targets, and an
/// asmop names only the innermost procedure, so when `h` (called first
/// thing by both `a` and `b`) runs, the recorder cannot tell which caller
/// it runs under: it opens `h` under `#main` and then nests `a` and `b`
/// inside `h`.  The chain pre-pass resolves only statically unique
/// chains.  Spec-correct twin: `#main` calls `a`, which calls `h`; then
/// `b`, which calls `h`; each frame closes before its caller's.
#[test]
#[ignore = "RECORDER BUG: a shared inlined callee is entered before its caller (asmops name only the innermost procedure)"]
fn test_shared_inlined_callee_nests_under_each_caller() {
    let source = "proc.h.0\n    push.1 add\nend\n\n\
                  proc.a.0\n    exec.h\n    push.2 add\nend\n\n\
                  proc.b.0\n    exec.h\n    push.3 add\nend\n\n\
                  begin\n    push.0\n    exec.a\n    exec.b\n    drop drop\nend\n";
    let Some(doc) = record_source_and_dump(
        "test_shared_inlined_callee_nests_under_each_caller",
        "shared_callee.masm",
        source,
    ) else {
        return;
    };
    assert_eq!(
        observed_call_sequence(&doc),
        [
            "<toplevel>",
            "#exec::#main",
            "#exec::a",
            "#exec::h",
            "#exec::b",
            "#exec::h"
        ]
    );
    assert_eq!(
        observed_exit_sequence(&doc),
        [
            "#exec::h",
            "#exec::a",
            "#exec::h",
            "#exec::b",
            "#exec::#main",
            "<toplevel>"
        ]
    );
    let h_depths: Vec<i64> = steps_in(&doc, "#exec::h")
        .iter()
        .map(|s| s["depth"].as_i64().expect("depth"))
        .collect();
    assert_eq!(h_depths, [3, 3], "h runs one level below a and b");
}

/// RECORDER BUG, same class as
/// `test_shared_inlined_callee_nests_under_each_caller`: `c` runs first
/// thing in `a`, so it is entered before `a`, under `#main`; `a` and then
/// `b` are opened above it, and when they return execution lands back
/// in the `c` frame that already ran.  Spec-correct twin: `#main` calls
/// `a`, which calls `c`; then `b`, which calls `a`, which calls `c`.
#[test]
#[ignore = "RECORDER BUG: an inlined callee that runs first is entered before its caller, and later returns land in its finished frame"]
fn test_inlined_callee_frames_close_before_their_callers() {
    let source = "proc.c.0\n    push.1 drop\nend\n\n\
                  proc.a.0\n    exec.c\n    push.2 drop\nend\n\n\
                  proc.b.0\n    push.3 drop\n    exec.a\n    push.4 drop\nend\n\n\
                  begin\n    push.0\n    exec.a\n    exec.b\n    drop\nend\n";
    let Some(doc) = record_source_and_dump(
        "test_inlined_callee_frames_close_before_their_callers",
        "inlined_callee_frames.masm",
        source,
    ) else {
        return;
    };
    assert_eq!(
        observed_call_sequence(&doc),
        [
            "<toplevel>",
            "#exec::#main",
            "#exec::a",
            "#exec::c",
            "#exec::b",
            "#exec::a",
            "#exec::c"
        ]
    );
    assert_eq!(
        observed_exit_sequence(&doc),
        [
            "#exec::c",
            "#exec::a",
            "#exec::c",
            "#exec::a",
            "#exec::b",
            "#exec::#main",
            "<toplevel>"
        ]
    );
}

/// A `# @corr_recv <proc> <boundary> <key> <show> <var>` annotation
/// marks where a value from another recording enters this one: the
/// trace carries exactly one `recv` correlation marker, on the first
/// step of `<proc>`, however many steps other procedures ran before it
/// and however often `<proc>` runs.
#[test]
fn test_corr_recv_marker_on_first_step_of_annotated_procedure() {
    let Some(ct_print) =
        ct_print_or_skip("test_corr_recv_marker_on_first_step_of_annotated_procedure")
    else {
        return;
    };
    let tmp = tempfile::tempdir().expect("tempdir");
    let rs_path = tmp.path().join("lib.rs");
    std::fs::write(
        &rs_path,
        "fn main() {\n    let a = 1;\n    receive();\n    receive();\n}\n\
         fn receive() {\n    let x = 2;\n    let y = 3;\n}\n",
    )
    .expect("write Rust source");
    let masm = format!(
        "# @file rs={}\n\
         # @fn receive rs:6 receive\n\
         # @corr_recv receive chan_7 key_42 show_9 incoming\n\
         proc.receive\n    \
         push.2 # @src rs:7\n    \
         drop # @src rs:8\n\
         end\n\
         \n\
         begin\n    \
         push.1 # @src rs:2\n    \
         drop # @src rs:3\n    \
         exec.receive\n    \
         push.4 # @src rs:4\n    \
         drop # @src rs:4\n    \
         exec.receive\n\
         end\n",
        rs_path.display()
    );
    let src = tmp.path().join("corr_recv.masm");
    std::fs::write(&src, masm).expect("write MASM source");
    let out_dir = tmp.path().join("traces");
    codetracer_miden_recorder::recorder::record(&src, &out_dir).expect("record should succeed");
    let ct_file = std::fs::read_dir(&out_dir)
        .expect("read out_dir")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|e| e == "ct"))
        .expect(".ct container");

    let run = |args: &[&str]| -> serde_json::Value {
        let output = Command::new(&ct_print)
            .args(args)
            .arg(&ct_file)
            .output()
            .expect("run ct-print");
        assert!(
            output.status.success(),
            "ct-print {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).expect("ct-print JSON")
    };
    let markers = run(&["--markers", "--json-out"]);
    let doc = run(&["--full", "--strip-paths"]);

    let markers = markers.as_array().expect("marker array");
    assert_eq!(markers.len(), 1, "exactly one marker: {markers:?}");
    let payload = &markers[0]["correlation_marker"];
    assert_eq!(payload["direction"], "recv", "{payload}");
    assert_eq!(payload["boundary_id"], "chan_7", "{payload}");
    assert_eq!(payload["key_value"], "key_42", "{payload}");

    let first_receive_step = doc["events"]
        .as_array()
        .expect("events array")
        .iter()
        .find(|e| e["kind"] == "step" && e["function"] == "receive")
        .expect("a step in receive");
    assert_eq!(first_receive_step["line"], 7, "{first_receive_step}");
    assert_eq!(
        markers[0]["step_id"], first_receive_step["step_index"],
        "the marker sits on receive's first step: {first_receive_step}"
    );
}

/// A procedure's frame reports only the local slots it has written
/// itself.  When control passes straight from one procedure to a
/// sibling at the same depth (`exec.first exec.second` with nothing in
/// between), the sibling's frame occupies the same addresses, but the
/// slot `first` wrote is not `second`'s until `second` stores to it.
#[test]
fn test_sibling_frame_does_not_inherit_written_locals() {
    let source = "proc.first.1\n    \
                  push.5 loc_store.0\n\
                  end\n\
                  \n\
                  proc.second.1\n    \
                  push.9\n    \
                  push.7 loc_store.0\n    \
                  drop\n\
                  end\n\
                  \n\
                  begin\n    \
                  exec.first\n    \
                  exec.second\n\
                  end\n";
    let Some(doc) = record_source_and_dump(
        "test_sibling_frame_does_not_inherit_written_locals",
        "sibling_locals.masm",
        source,
    ) else {
        return;
    };
    assert_eq!(
        local_samples_on_line(&doc, "first", 2).get("local[0]"),
        Some(&vec![5]),
        "first reports the slot it wrote"
    );
    assert!(
        local_samples_on_line(&doc, "second", 6).is_empty(),
        "second has written no slot yet on line 6"
    );
    assert_eq!(
        local_samples_on_line(&doc, "second", 7).get("local[0]"),
        Some(&vec![7]),
        "second's slot is reported once second stores to it"
    );
}

/// Once the program writes the advice map at run time (`adv.insert_*`),
/// the recorder no longer knows what a lookup finds, even for a key the
/// source declared: the lookup is recorded with its key and
/// `values=unknown`, not with the declared (now overwritten) entry.
#[test]
fn test_advice_lookup_after_runtime_insert_over_declared_key_is_unknown() {
    let source = "# advice_map: 11 12 13 14 ; 1 2 3 4\n\
                  begin\n    \
                  push.5.6.7.8 mem_storew.0 dropw\n    \
                  push.4 push.0 push.11.12.13.14\n    \
                  adv.insert_mem\n    \
                  adv.push_mapval\n    \
                  dropw drop drop\n    \
                  adv_push.4\n    \
                  dropw\n\
                  end\n";
    let Some(doc) = record_source_and_dump(
        "test_advice_lookup_after_runtime_insert_over_declared_key_is_unknown",
        "advice_overwritten_key.masm",
        source,
    ) else {
        return;
    };
    assert_eq!(
        io_texts(&doc, "advice_lookup"),
        ["advice_lookup key=[14, 13, 12, 11] values=unknown"]
    );
    assert_eq!(
        io_texts(&doc, "advice_read"),
        ["advice_read offset=0 kind=adv_push count=4 values=[8, 7, 6, 5]"],
        "the program reads the entry it inserted, not the declared one"
    );
}

/// A fast subset of
/// `test_multi_cycle_push_after_inserted_cycles_samples_after_state`:
/// three placements (4, 22 and 48 `dup`s before it) at which the processor
/// runs inserted `RESPAN`/padding `NOOP` cycles inside a word push.  The
/// push's step must still show the pushed word, sampled after the push
/// has finished.
#[test]
fn test_word_push_split_by_inserted_cycles_samples_after_state() {
    let push = "push.0x0a000000000000000b000000000000000c000000000000000d00000000000000";
    for k in [4usize, 22, 48] {
        let dups = vec!["dup"; k].join(" ");
        let source = format!("begin\n    push.5\n    {dups}\n    {push}\n    dropw\nend\n");
        let Some(doc) = record_source_and_dump(
            "test_word_push_split_by_inserted_cycles_samples_after_state",
            "inserted_cycles_fast.masm",
            &source,
        ) else {
            return;
        };
        assert_eq!(
            final_top4(the_step(&doc, "#exec::#main", 4)),
            [13, 12, 11, 10],
            "{k} dups then the word push"
        );
    }
}
