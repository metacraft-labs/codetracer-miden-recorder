//! Tracer implementation for the Miden VM.
//!
//! Steps through a Miden program using `execute_iter` and emits
//! CodeTracer trace events (steps, calls, returns, variables).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use codetracer_trace_types::{EventLogKind, FunctionId, Line, NONE_VALUE, TypeKind, ValueRecord};
use codetracer_trace_writer_nim::NimTraceWriter;
use codetracer_trace_writer_nim::trace_writer::TraceWriter;
use eyre::{Context, Result, eyre};
use miden_assembly::Assembler;
use miden_core::crypto::merkle::{MerkleStore, MerkleTree};
use miden_core::{Felt, Word};
use miden_processor::{
    AdviceInputs, AsmOpInfo, DefaultHost, MemAdviceProvider, Operation, StackInputs, VmState,
    execute_iter,
};
use miden_stdlib::StdLibrary;

// The on-disk container produced by the recorder is always the canonical
// multi-stream CTFS bundle (`Recorder-CLI-Conventions.md` §4 in
// `codetracer-specs`): `line_counted_writer` pins it.
use crate::line_counts::{LineCountedPaths, line_counted_writer};
use crate::source_map::SourceMap;

/// Writer sink supporting both the real `NimTraceWriter` (with native
/// correlation-marker support) and generic `Box<dyn TraceWriter + Send>` used
/// by in-memory unit tests.
enum WriterSink {
    Nim(NimTraceWriter),
    Dyn(Box<dyn TraceWriter + Send>),
}

struct CorrelationMarker<'a> {
    direction: &'a str,
    boundary: &'a str,
    key_value: &'a str,
    show_value: &'a str,
    description: &'a str,
    key_text: &'a str,
    show_text: &'a str,
}

impl WriterSink {
    fn as_writer_mut(&mut self) -> &mut (dyn TraceWriter + Send) {
        match self {
            WriterSink::Nim(w) => w,
            WriterSink::Dyn(w) => &mut **w,
        }
    }

    fn mark_correlation(&mut self, marker: &CorrelationMarker<'_>) {
        if let WriterSink::Nim(w) = self
            && let Err(e) = w.mark_correlation(
                marker.direction,
                marker.boundary,
                marker.key_value,
                marker.show_value,
                marker.description,
                marker.key_text,
                marker.show_text,
            )
        {
            eprintln!("warning: mark_correlation failed: {e}");
        }
    }

    fn into_boxed(self) -> Box<dyn TraceWriter + Send> {
        match self {
            WriterSink::Nim(w) => Box::new(w),
            WriterSink::Dyn(w) => w,
        }
    }
}

/// Compiler-emitted source-map & variable-name annotations for Rust->Miden
/// programs compiled into MASM.
#[derive(Debug, Default)]
struct SourceAnnotations {
    /// alias -> canonical file path (e.g. `rs` -> `.../lib.rs`)
    files: HashMap<String, PathBuf>,
    /// Optional entry `(path, line)` for `TraceWriter::start`.
    entry: Option<(PathBuf, u32)>,
    /// bare proc name -> `(path, decl_line, display_name)`
    fn_decls: HashMap<String, (PathBuf, u32, String)>,
    /// `(bare_proc_name, slot_idx)` -> Rust local variable name
    var_names: HashMap<(String, u32), String>,
    /// `(bare_proc_name, arg_idx)` -> Rust parameter name
    arg_names: HashMap<(String, usize), String>,
    /// 1-based MASM line -> `(target_path, target_line)`
    line_map: HashMap<u32, (PathBuf, u32)>,
    /// Optional cross-process correlation recv trigger:
    /// `(bare_proc_name, boundary, key, show_value, var_name)`
    corr_recv: Option<(String, String, String, String, String)>,
}

impl SourceAnnotations {
    fn parse(source: &str) -> Self {
        let mut ann = Self::default();
        // First pass: collect `# @file alias=path`
        for line in source.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("# @file ")
                && let Some((alias, p)) = rest.trim().split_once('=')
            {
                ann.files
                    .insert(alias.trim().to_string(), PathBuf::from(p.trim()));
            }
        }
        if ann.files.is_empty() {
            return ann;
        }
        // Second pass: collect @entry, @fn, @var, @arg, @corr_recv, and inline `# @src alias:line`
        for (idx, line) in source.lines().enumerate() {
            let masm_line = (idx + 1) as u32;
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("# @entry ") {
                if let Some((alias, lnum)) = rest.trim().split_once(':')
                    && let (Some(path), Ok(ln)) =
                        (ann.files.get(alias.trim()), lnum.trim().parse::<u32>())
                {
                    ann.entry = Some((path.clone(), ln));
                }
            } else if let Some(rest) = trimmed.strip_prefix("# @fn ") {
                let parts: Vec<&str> = rest.split_whitespace().collect();
                if parts.len() >= 2 {
                    let proc_name = parts[0].to_string();
                    let display = parts
                        .get(2)
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| proc_name.clone());
                    if let Some((alias, lnum)) = parts[1].split_once(':')
                        && let (Some(path), Ok(ln)) = (ann.files.get(alias), lnum.parse::<u32>())
                    {
                        ann.fn_decls.insert(proc_name, (path.clone(), ln, display));
                    }
                }
            } else if let Some(rest) = trimmed.strip_prefix("# @var ") {
                let parts: Vec<&str> = rest.split_whitespace().collect();
                if parts.len() >= 2 {
                    let proc_name = parts[0].to_string();
                    if let Some((slot_s, vname)) = parts[1].split_once('=')
                        && let Ok(slot) = slot_s.parse::<u32>()
                    {
                        ann.var_names.insert((proc_name, slot), vname.to_string());
                    }
                }
            } else if let Some(rest) = trimmed.strip_prefix("# @arg ") {
                let parts: Vec<&str> = rest.split_whitespace().collect();
                if parts.len() >= 2 {
                    let proc_name = parts[0].to_string();
                    if let Some((idx_s, aname)) = parts[1].split_once('=')
                        && let Ok(aidx) = idx_s.parse::<usize>()
                    {
                        ann.arg_names.insert((proc_name, aidx), aname.to_string());
                    }
                }
            } else if let Some(rest) = trimmed.strip_prefix("# @corr_recv ") {
                let parts: Vec<&str> = rest.split_whitespace().collect();
                if parts.len() >= 5 {
                    ann.corr_recv = Some((
                        parts[0].to_string(),
                        parts[1].to_string(),
                        parts[2].to_string(),
                        parts[3].to_string(),
                        parts[4].to_string(),
                    ));
                }
            }
            if let Some(src_pos) = line.find("# @src ") {
                let spec = line[src_pos + 7..].trim();
                let token = spec.split_whitespace().next().unwrap_or("");
                if let Some((alias, lnum)) = token.split_once(':')
                    && let (Some(path), Ok(ln)) = (ann.files.get(alias), lnum.parse::<u32>())
                {
                    ann.line_map.insert(masm_line, (path.clone(), ln));
                }
            }
        }
        ann
    }

    fn is_active(&self) -> bool {
        !self.files.is_empty()
    }
}

/// The main tracer struct that captures Miden VM execution traces.
pub struct MidenTracer {
    writer: WriterSink,
    /// Miden "felt" type id (registered once).
    felt_type_id: Option<codetracer_trace_types::TypeId>,
    /// Miden "Word" type id -- a 4-felt compound value emitted as
    /// `ValueRecord::Sequence` after every Word load or store
    /// (`mem_loadw` / `loc_loadw` / `mem_storew` / `loc_storew`).
    word_type_id: Option<codetracer_trace_types::TypeId>,
}

impl MidenTracer {
    /// Trace a MASM program and write a CodeTracer CTFS trace bundle.
    pub fn trace_program(source_path: &Path, source_code: &str, out_dir: &Path) -> Result<()> {
        std::fs::create_dir_all(out_dir)
            .with_context(|| format!("cannot create output dir: {}", out_dir.display()))?;

        let events_path = out_dir.join("trace.bin");
        let annotations = SourceAnnotations::parse(source_code);

        let program_str = if let Some((ref entry_path, _)) = annotations.entry {
            entry_path.to_string_lossy().to_string()
        } else {
            source_path.to_string_lossy().to_string()
        };
        let mut writer = line_counted_writer(&program_str, &events_path)?;
        let mut lcp = LineCountedPaths::default();
        lcp.register(&mut writer, source_path, source_code)?;
        for path in annotations.files.values() {
            if let Ok(text) = std::fs::read_to_string(path) {
                lcp.register(&mut writer, path, &text)?;
            }
        }

        Self::trace_program_with_sink(source_path, source_code, WriterSink::Nim(writer), |_w| {
            Ok(())
        })?;
        Ok(())
    }

    /// Trace a MASM program using the provided writer.
    pub fn trace_program_with_writer<F>(
        source_path: &Path,
        source_code: &str,
        writer: Box<dyn TraceWriter + Send>,
        begin_fn: F,
    ) -> Result<Box<dyn TraceWriter + Send>>
    where
        F: FnOnce(&mut (dyn TraceWriter + Send)) -> Result<()>,
    {
        let sink = Self::trace_program_with_sink(
            source_path,
            source_code,
            WriterSink::Dyn(writer),
            begin_fn,
        )?;
        Ok(sink.into_boxed())
    }

    fn trace_program_with_sink<F>(
        source_path: &Path,
        source_code: &str,
        writer: WriterSink,
        begin_fn: F,
    ) -> Result<WriterSink>
    where
        F: FnOnce(&mut (dyn TraceWriter + Send)) -> Result<()>,
    {
        // -- 1. Assemble in debug mode -----------------------------------------------
        // The MASM standard library is loaded so MASM sources can use
        // `use.std::*` directives (e.g. `use.std::math::u64`,
        // `use.std::sys`) and the assembler resolves the imported
        // procedures.  Without this load, every `use.std::*`
        // directive errors out at assembly time -- see
        // `test-programs/masm/stdlib_imports_test.masm`.
        let stdlib = StdLibrary::default();
        // Optional kernel: parse `# kernel_module:` blocks from the
        // source so fixtures that exercise `syscall.X` can declare
        // their kernel procedures inline.  When a kernel block is
        // present, use `Assembler::with_kernel` so the assembler
        // resolves `syscall.X` references; when absent, fall back
        // to `Assembler::default()`.  The kernel's MAST forest is
        // also loaded into the host below so the runtime can
        // resolve syscall procedures by digest.
        let kernel_src = parse_kernel_module(source_code);
        let kernel_library = if let Some(ref ks) = kernel_src {
            let sm = miden_assembly::DefaultSourceManager::default();
            let sm: std::sync::Arc<dyn miden_assembly::SourceManager> = std::sync::Arc::new(sm);
            Some(
                Assembler::new(sm)
                    .with_debug_mode(true)
                    .assemble_kernel(ks.as_str())
                    .map_err(|e| eyre!("failed to assemble inline kernel: {e}"))?,
            )
        } else {
            None
        };
        let assembler = if let Some(ref klib) = kernel_library {
            let sm = klib.mast_forest().clone();
            // Need to thread a fresh source manager through both the
            // kernel and the with_kernel assembler.  Use a shared
            // SourceManager here.
            let _ = sm; // silence unused
            let sm: std::sync::Arc<dyn miden_assembly::SourceManager> =
                std::sync::Arc::new(miden_assembly::DefaultSourceManager::default());
            Assembler::with_kernel(sm, klib.clone())
                .with_debug_mode(true)
                .with_library(stdlib.clone())
                .map_err(|e| eyre!("failed to load miden stdlib: {e}"))?
        } else {
            Assembler::default()
                .with_debug_mode(true)
                .with_library(stdlib.clone())
                .map_err(|e| eyre!("failed to load miden stdlib: {e}"))?
        };
        let source_manager = assembler.source_manager();
        let program = assembler
            .assemble_program(source_path.to_path_buf())
            .map_err(|e| eyre!("assembly failed: {e}"))?;

        // -- 2. Execute with iterator -------------------------------------------------
        // The host's MAST forest store must also receive the stdlib's
        // MAST forest -- the assembler emits external references (32-byte
        // root digests) for stdlib procedures and the processor resolves
        // them by digest at runtime via the host.  Loading the stdlib
        // into the assembler alone is not sufficient: the run-time error
        // would be `no MAST forest contains the procedure with root
        // digest 0x...`.
        // Parse `# operand_stack: V0, V1, ...` so fixtures that
        // need a non-default initial operand stack (e.g. Falcon
        // verification with PK + MSG pre-staged) can declare
        // their inputs inline.  StackInputs::new reverses the
        // values: the LAST item in the source list ends up on
        // top of the operand stack.
        let stack_input_values = parse_operand_stack(source_code);
        let stack_inputs = if stack_input_values.is_empty() {
            StackInputs::default()
        } else {
            StackInputs::try_from_ints(stack_input_values.iter().copied())
                .map_err(|e| eyre!("invalid `# operand_stack:` declaration: {e}"))?
        };
        // Parse `# advice_stack: V0, V1, ...` from the MASM source so
        // fixtures that exercise advice-tape ops (`adv_push.N`,
        // `adv_loadw`) can declare their inputs inline.  The advice
        // stack is FIFO-on-pop (the first declared value is the
        // first popped by `adv_push.1`); the parser collects the
        // declared values in source order and `with_stack_values`
        // pushes them onto the advice stack in that order.  See
        // `advice_tape_test.masm` for the canonical fixture shape.
        let advice_stack = parse_advice_stack(source_code);
        let mut advice_inputs = AdviceInputs::default()
            .with_stack_values(advice_stack.iter().copied())
            .map_err(|e| eyre!("invalid `# advice_stack:` declaration: {e}"))?;
        // Parse `# advice_map: <key_word_felts>; <value_felts>`
        // declarations so fixtures that need pre-populated advice-map
        // entries (e.g. Falcon signatures keyed by Rpo256 digest)
        // can declare their inputs inline.  Each declaration's key
        // is exactly 4 felts (a Word, the canonical Rpo256 digest
        // size), and the value is an arbitrary-length felt vector.
        let advice_map_entries = parse_advice_map(source_code);
        for (key, values) in &advice_map_entries {
            advice_inputs.extend_map([(*key, values.clone())]);
        }
        // Parse `# merkle_tree: leaf0_w0 leaf0_w1 leaf0_w2 leaf0_w3, ...`
        // declarations from the source so fixtures that exercise
        // `mtree_get` / `mtree_set` / `mtree_verify` can declare the
        // tree contents inline.  Each parsed tree is materialised
        // into a `MerkleTree`, its inner nodes are extended into the
        // advice provider's `MerkleStore`, and the tree's root is
        // tracked separately so the test can stage the root on the
        // operand stack via `# merkle_root_inputs:`.
        let merkle_trees = parse_merkle_trees(source_code);
        if !merkle_trees.is_empty() {
            let mut store = MerkleStore::default();
            for leaves in &merkle_trees {
                let tree = MerkleTree::new(leaves.clone())
                    .map_err(|e| eyre!("invalid `# merkle_tree:` declaration: {e}"))?;
                store.extend(tree.inner_nodes());
            }
            advice_inputs = advice_inputs.with_merkle_store(store);
        }
        let mut host = DefaultHost::new(MemAdviceProvider::from(advice_inputs));
        host.load_mast_forest(stdlib.mast_forest().clone())
            .map_err(|e| eyre!("failed to load stdlib MAST forest into host: {e}"))?;
        // Load the kernel's MAST forest into the host so the runtime
        // can resolve `syscall.X` invocations by digest.  Without
        // this load, syscall execution errors with "procedure with
        // root <digest> was not found in the kernel".
        if let Some(ref klib) = kernel_library {
            host.load_mast_forest(klib.mast_forest().clone())
                .map_err(|e| eyre!("failed to load kernel MAST forest into host: {e}"))?;
        }
        let vm_state_iter = execute_iter(&program, stack_inputs, &mut host, source_manager);

        // -- 3. Build source map for byte-offset -> line mapping ----------------------
        let source_map = SourceMap::from_source(source_path, source_code);
        let annotations = SourceAnnotations::parse(source_code);

        // -- 4. Set up the tracer with the provided writer ----------------------------
        let mut tracer = MidenTracer {
            writer,
            felt_type_id: None,
            word_type_id: None,
        };

        // -- 5. Initialise output streams via callback --------------------------------
        begin_fn(tracer.writer.as_writer_mut())?;

        // -- 6. Start the trace (must be called before registering any types) -----------
        let (start_path, start_line) = if let Some((ref ep, el)) = annotations.entry {
            (ep.as_path(), Line(el as i64))
        } else {
            (source_path, Line(1))
        };
        TraceWriter::start(tracer.writer.as_writer_mut(), start_path, start_line);

        // Register the "felt" type (after start, so that "None" gets TypeId(0)).
        let felt_type_id =
            TraceWriter::ensure_type_id(tracer.writer.as_writer_mut(), TypeKind::Int, "felt");
        tracer.felt_type_id = Some(felt_type_id);

        // Register the "Word" type -- the canonical 4-felt Miden
        // compound value surfaced after every Word load or store.
        let word_type_id =
            TraceWriter::ensure_type_id(tracer.writer.as_writer_mut(), TypeKind::Seq, "Word");
        tracer.word_type_id = Some(word_type_id);

        // -- 7. Walk VM states --------------------------------------------------------
        tracer.process_vm_states(vm_state_iter, &source_map, source_path, &annotations)?;

        // -- 8. Finish writing --------------------------------------------------------
        TraceWriter::finish_writing_trace_events(tracer.writer.as_writer_mut())
            .map_err(|e| eyre!("{e}"))?;
        tracer
            .writer
            .as_writer_mut()
            .write_meta_dat("codetracer-miden-recorder")
            .map_err(|e| eyre!("{e}"))?;
        TraceWriter::close(tracer.writer.as_writer_mut()).map_err(|e| eyre!("{e}"))?;

        Ok(tracer.writer)
    }

    /// Walk the VM state iterator, emitting trace events.
    fn process_vm_states(
        &mut self,
        vm_state_iter: miden_processor::VmStateIterator,
        source_map: &SourceMap,
        source_path: &Path,
        annotations: &SourceAnnotations,
    ) -> Result<()> {
        let felt_type_id = self.felt_type_id.unwrap();
        let word_type_id = self.word_type_id.unwrap();

        // Parse num_locals for each procedure from the MASM source.
        let proc_locals = parse_proc_locals(source_map.source_code());
        let call_graph = parse_call_graph(source_map.source_code());
        let parent_map = build_parent_map(&call_graph);

        let mut function_ids: HashMap<String, FunctionId> = HashMap::new();
        for proc_name in proc_locals.keys() {
            let prefixed = format!("#exec::{}", proc_name);
            let (fn_path, fn_line, fn_display) =
                if let Some((p, ln, disp)) = annotations.fn_decls.get(proc_name) {
                    (p.as_path(), Line(*ln as i64), disp.as_str())
                } else {
                    (source_path, Line(1), prefixed.as_str())
                };
            let fid = TraceWriter::ensure_function_id(
                self.writer.as_writer_mut(),
                fn_display,
                fn_path,
                fn_line,
            );
            function_ids.insert(prefixed, fid);
        }

        // Tracking state between iterations.
        let mut prev_loc: Option<(PathBuf, u32)> = None;
        let mut prev_context_name: Option<String> = None;
        let mut current_bare_proc: String = String::new();
        let mut current_is_rust: bool = false;
        let mut corr_emitted: bool = false;
        // The instructions the current step has run, each identified by
        // its op and the byte offset of its source span.  When execution
        // stays on the same line but runs one of them again, a loop body
        // (`repeat.N` is unrolled, `while.true` branches back) has wrapped
        // to a new iteration, and that iteration starts a new step --
        // without this signal the line-change dedup below would collapse
        // every iteration into a single step event, which the GUI's
        // step-over cannot navigate through.  The source span tells a
        // loop-back apart from a later instruction with the same text on
        // the same line (the second `push.0` of `push.0 push.1 push.0`),
        // and covers a one-instruction body (`add.3` alone on its line)
        // and a whole loop on one line (`drop repeat.3 add.1 end`).  See
        // `test_loop_bodies_record_one_step_per_iteration`.
        let mut step_instrs: Vec<(String, u32)> = Vec::new();
        // Local slots of the current frame that a `loc_store.N` has
        // written. Only those are reported: an unwritten slot holds
        // whatever an earlier frame left at that address.
        let mut active_locals: BTreeSet<u32> = BTreeSet::new();
        // The written slots of every frame below the current one,
        // indexed by `context_stack` depth, so a caller's locals are
        // reported again once its callee returns.
        let mut caller_locals: Vec<BTreeSet<u32>> = Vec::new();
        // Stack of context names for call/return tracking.
        let mut context_stack: Vec<String> = Vec::new();
        // Current procedure's num_locals for memory address calculation.
        let mut current_num_locals: u16 = 0;
        // (`function_ids` cache is initialised above with the static
        // pre-registration of every declared procedure — see the
        // `proc_locals` loop above.)  This cache deduplicates by
        // `context_name`: the Nim FFI's `ensure_function_id` keys on
        // (name, path, line), so calling it from a *different* asmop
        // line for the same procedure would otherwise mint a fresh,
        // non-interned function id (a writer-level quirk that bites
        // the inner call-emitting branch below if the same procedure
        // is re-entered from a different asmop boundary).
        // Set when the recorder synthesised an explicit
        // `register_call(#main)` for the begin-block — we need to emit
        // a matching `register_return` after the main loop so the
        // call/return event count stays balanced (and the writer's
        // call stack closes #main before the final
        // close-the-toplevel-frame return below).
        let mut synthesised_main_call = false;
        // Set when the recorder synthesised an inlined-chain
        // `register_call` for the leaf procedure observed first (e.g.
        // `inner` in `nested_calls_test`).  The intermediate callers
        // are pushed onto `context_stack`; the leaf is the writer's
        // current top.  We need an extra `register_return` at end-of-
        // trace to close the leaf, mirroring the synthesised call.
        let mut synthesised_chain_leaf = false;

        // Tracks whether the VM iterator surfaced an execution error; if so we
        // route it through `register_special_event(Error, ...)` so the
        // frontend's error channel surfaces the runtime failure (mirrors
        // Cairo 1.50 CairoPanic, Fuel 1.53 Panic/Revert and PolkaVM 1.55
        // Trap/Segfault routing). The trace is still finalised cleanly so
        // partial step / call records leading up to the failure remain
        // navigable in the calltrace pane.
        let mut vm_error: Option<String> = None;

        // A Word value loaded or stored by a Word memory asmop
        // (`mem_loadw`, `loc_loadw`, `mem_storew`, `loc_storew`) and an
        // advice-tape read (`adv_push.N`, `adv_loadw`, `adv_pipe`) are
        // both harvested on the cycle that completes
        // the instruction, when the loaded or lifted felts are on top
        // of the operand stack.  A multi-cycle instruction completes
        // after its step was registered, so the value is recorded at
        // once, in the step of the line that performed it.  A
        // one-cycle instruction completes on its first cycle, before
        // its step is registered, so the value waits here and is
        // recorded right after the step, in the same cycle.
        let mut pending_word: Option<Vec<i64>> = None;

        // Advice-tape reads surface in the io_event channel as
        // `register_special_event(EventLogKind::Read, "advice_read",
        // content)` (parallel to the `EventLogKind::Error` routing for
        // VM errors), with the `advice_read` discriminator leading the
        // content so downstream tooling can filter on the advice-tape
        // source.  The content is
        // `advice_read offset=N kind=K count=C values=[v0, v1, ...]`:
        // N is the number of felts the program consumed from the advice
        // stack before this read (every `adv_push.N`, `adv_loadw` and
        // `adv_pipe` pops felts; nothing else does), K the reading
        // instruction, C the number of felts popped, and the values are
        // the operand-stack top after the read (Miden lands them
        // reversed; `adv_pipe` lands its two words as the top eight).
        // Instructions that push onto the advice stack (a map lookup,
        // the u32/u64 division helpers) do not move N, so N is a
        // consumption count and equals a position in the declared
        // `# advice_stack:` only while nothing has been pushed.
        //
        // An advice-map lookup (`adv.push_mapval`, `adv.push_mapvaln`)
        // surfaces the same way under the `advice_lookup` discriminator,
        // with content `advice_lookup key=[k0, k1, k2, k3] count=C
        // values=[v0, v1, ...]`: the key is the operand-stack top word
        // the lookup used (top first, as the stack holds it) and the
        // values are the map entry it found, in map order, which the
        // instruction pushes onto the advice stack for later reads.  The
        // values come from the program's `# advice_map:` declarations,
        // the later one winning for a key declared twice, as in the
        // advice provider.  When they cannot (the key is not declared,
        // or an `adv.insert_*` has written the map at run time) the
        // content is `advice_lookup key=[k0, k1, k2, k3] values=unknown`:
        // the recorder does not see the provider's map.
        let mut pending_advice_event: Option<(&'static str, String)> = None;
        let mut advice_offset: u64 = 0;
        let advice_map = parse_advice_map(source_map.source_code());
        let mut advice_map_written = false;

        // The most recent operand-stack top (`stack[0]`) observed at a
        // processed asmop boundary.  When a callee returns, Miden's
        // `call`/`syscall`/`dyncall` convention restores the caller's
        // context with the top 16 operand-stack elements shared across
        // the boundary, so the callee leaves its result at `stack[0]`
        // for the caller to consume (see Miden's
        // `execution_contexts.md`: "The top 16 elements of the stack
        // can be used to pass parameters and return values between the
        // caller and the callee").  At the call->return transition
        // boundary the recorder re-observes that value FROM THE
        // CALLER'S FRAME by attaching it as the `register_return`
        // value, so the caller's view of the callee's returned
        // operand-stack result is preserved even when the caller's next
        // asmop is a consuming op (`drop`, the next `push`).  Captured
        // at the END of each processed asmop so at the return boundary
        // it holds the callee's final after-state result.  `None` when
        // the returning context left an empty operand stack.
        let mut last_stack_top: Option<i64> = None;
        // Full top-4 operand stack snapshot captured at the LAST cycle of the
        // most recently completed asmop. Used at call boundaries so `s0..s3`
        // reflect the caller's pre-call operand stack rather than cycle-1
        // internal micro-ops (like `loc_store`'s `fmp` offset push).
        let mut last_completed_stack: Vec<i64> = Vec::new();
        // Inserted-cycle bookkeeping for the current asmop (see the loop
        // head): how many RESPAN / padding NOOP cycles ran inside it, and,
        // once its nominal last cycle is reached early, the asmop plus the
        // number of its own operations still to run before it completes.
        let mut inserted_in_asmop: u8 = 0;
        let mut deferred_completion: Option<(AsmOpInfo, u8)> = None;

        for result in vm_state_iter {
            let state: VmState = match result {
                Ok(s) => s,
                Err(e) => {
                    vm_error = Some(format!("{e}"));
                    break;
                }
            };

            // An asmop's `num_cycles` is fixed at assembly time and counts
            // only the instruction's own operations.  When the MAST builder
            // later splits the block into operation batches, the processor
            // runs cycles of its own inside the instruction's window: a
            // `RESPAN` between batches, a `NOOP` after an immediate-value
            // operation that ends an operation group, and padding `NOOP`s
            // at the end of a batch (miden-processor 0.14
            // `execute_op_batch`).  Each such cycle pushes one of the
            // instruction's operations past `cycle_idx == num_cycles`, onto
            // a cycle that carries no asmop.  Count the inserted cycles seen
            // inside the current asmop and treat the cycle of its last own
            // operation as its final cycle, so post-op values are sampled
            // after the instruction has finished.
            let deferred_asmop: AsmOpInfo;
            let (asmop, completes_deferred): (&AsmOpInfo, bool) = match state.asmop.as_ref() {
                Some(a) => {
                    // A new asmop starting while an earlier one still has
                    // trailing operations pending cannot happen (they
                    // precede the next asmop's first cycle); drop the stale
                    // entry rather than misattribute it.
                    deferred_completion = None;
                    (a, false)
                }
                None => match deferred_completion.take() {
                    // A further inserted cycle among the trailing ones.
                    Some((a, remaining)) if is_inserted_cycle(state.op.as_ref(), &a) => {
                        deferred_completion = Some((a, remaining));
                        continue;
                    }
                    Some((a, 1)) => {
                        deferred_asmop = a;
                        (&deferred_asmop, true)
                    }
                    Some((a, remaining)) => {
                        deferred_completion = Some((a, remaining - 1));
                        continue;
                    }
                    // Skip cycles without assembly-level info.
                    None => continue,
                },
            };
            if !completes_deferred {
                if asmop.cycle_idx() == 1 {
                    inserted_in_asmop = 0;
                } else if is_inserted_cycle(state.op.as_ref(), asmop) {
                    inserted_in_asmop += 1;
                }
            }
            let at_nominal_last = asmop.cycle_idx() == asmop.num_cycles();
            if !completes_deferred && at_nominal_last && inserted_in_asmop > 0 {
                deferred_completion = Some((asmop.clone(), inserted_in_asmop));
            }
            // True on the cycle after which the instruction's operations
            // have all run.
            let completes_asmop = completes_deferred || (at_nominal_last && inserted_in_asmop == 0);
            // One-cycle instructions are completed inside the first-cycle
            // path below (after their step is registered); every other
            // completion is handled here.
            let completed_by_first_cycle_path = !completes_deferred && asmop.cycle_idx() == 1;

            // Word loads and stores, RPO digests, and advice-tape reads
            // (see `pending_word`).
            if completes_asmop
                && let Some(at) = recorded_word_position(asmop.op())
                && state.stack.len() >= at + 4
            {
                let word: Vec<i64> = (at..at + 4)
                    .map(|i| state.stack[i].as_int() as i64)
                    .collect();
                if completed_by_first_cycle_path {
                    pending_word = Some(word);
                } else {
                    register_word(
                        self.writer.as_writer_mut(),
                        word,
                        felt_type_id,
                        word_type_id,
                    );
                }
            }
            if completes_asmop {
                let op_for_capture = asmop.op();
                let read: Option<(&str, u32)> =
                    if let Some(n) = parse_adv_push_count(op_for_capture) {
                        Some(("adv_push", n))
                    } else if is_adv_loadw(op_for_capture) {
                        Some(("adv_loadw", 4))
                    } else if op_for_capture == "adv_pipe" {
                        Some(("adv_pipe", 8))
                    } else {
                        None
                    };
                if let Some((kind, n)) = read
                    && state.stack.len() >= n as usize
                {
                    let values: Vec<String> = (0..n as usize)
                        .map(|i| (state.stack[i].as_int() as i64).to_string())
                        .collect();
                    let content = format!(
                        "advice_read offset={advice_offset} kind={kind} count={n} values=[{}]",
                        values.join(", ")
                    );
                    advice_offset += u64::from(n);
                    if completed_by_first_cycle_path {
                        pending_advice_event = Some(("advice_read", content));
                    } else {
                        TraceWriter::register_special_event(
                            self.writer.as_writer_mut(),
                            EventLogKind::Read,
                            "advice_read",
                            &content,
                        );
                    }
                }
                if is_advice_map_lookup(op_for_capture) && state.stack.len() >= 4 {
                    let content = advice_lookup_content(&state, &advice_map, advice_map_written);
                    if completed_by_first_cycle_path {
                        pending_advice_event = Some(("advice_lookup", content));
                    } else {
                        TraceWriter::register_special_event(
                            self.writer.as_writer_mut(),
                            EventLogKind::Read,
                            "advice_lookup",
                            &content,
                        );
                    }
                }
                if op_for_capture.starts_with("adv.insert_") {
                    advice_map_written = true;
                }
            }

            // A `loc_store.N` has written its slot only once its last
            // cycle ran; report the slot from that state, inside the
            // step of the line that stored it. (A one-cycle store is
            // handled after its step is registered, further below.)
            if completes_asmop
                && !completed_by_first_cycle_path
                && let Some(slots) = parse_loc_store(asmop.op())
            {
                active_locals.extend(slots);
                emit_active_locals(
                    self.writer.as_writer_mut(),
                    &state,
                    &active_locals,
                    current_num_locals,
                    felt_type_id,
                    &current_bare_proc,
                    annotations,
                );
            }

            // Capture post-op operand stack at the final cycle of each asmop.
            if completes_asmop && !completed_by_first_cycle_path {
                let d = state.stack.len().min(4);
                last_completed_stack.clear();
                for i in 0..d {
                    let v = state.stack[i].as_int() as i64;
                    last_completed_stack.push(v);
                    if !current_is_rust {
                        TraceWriter::register_variable_with_full_value(
                            self.writer.as_writer_mut(),
                            &format!("stack[{i}]"),
                            ValueRecord::Int {
                                i: v,
                                type_id: felt_type_id,
                            },
                        );
                    }
                }
                last_stack_top = last_completed_stack.first().copied();
            }

            // Only process the first cycle of each assembly instruction to avoid duplicates.
            if completes_deferred || asmop.cycle_idx() != 1 {
                continue;
            }

            let asm_ref: &miden_processor::AssemblyOp = asmop.as_ref();
            let op_str = asmop.op();
            let context_name = asmop.context_name().to_string();
            let bare_ctx = bare_proc_name(&context_name).to_string();

            // -- Resolve source location -------------------------------------------------
            let (masm_line, instr_start) = if let Some(loc) = asm_ref.location() {
                let start_byte: u32 = loc.start.into();
                (source_map.byte_to_line(start_byte), start_byte)
            } else {
                // No location info — skip.
                continue;
            };

            let (step_path, step_line): (PathBuf, u32) =
                if let Some((mapped_path, mapped_line)) = annotations.line_map.get(&masm_line) {
                    (mapped_path.clone(), *mapped_line)
                } else if annotations.is_active() {
                    // When source-map annotations are active, skip unmapped prologue/wiring ops
                    // that belong to synthetic glue outside mapped Rust/MASM source lines.
                    if let Some((fn_path, fn_line, _)) = annotations.fn_decls.get(&bare_ctx) {
                        (fn_path.clone(), *fn_line)
                    } else {
                        continue;
                    }
                } else {
                    (source_path.to_path_buf(), masm_line)
                };
            let step_is_rust = step_path.extension().and_then(|e| e.to_str()) == Some("rs");

            // -- Call / Return detection via context_name changes ------------------------
            if prev_context_name.as_deref() != Some(&context_name) {
                let depth_before = context_stack.len();
                let new_fn_id = if let Some(&existing) = function_ids.get(&context_name) {
                    existing
                } else {
                    let (fn_path, fn_line, fn_display) =
                        if let Some((p, ln, disp)) = annotations.fn_decls.get(&bare_ctx) {
                            (p.as_path(), Line(*ln as i64), disp.as_str())
                        } else {
                            (
                                step_path.as_path(),
                                Line(step_line as i64),
                                context_name.as_str(),
                            )
                        };
                    let fid = TraceWriter::ensure_function_id(
                        self.writer.as_writer_mut(),
                        fn_display,
                        fn_path,
                        fn_line,
                    );
                    function_ids.insert(context_name.clone(), fid);
                    fid
                };

                if prev_context_name.is_none() {
                    let bare = bare_proc_name(&context_name);
                    if bare == "#main" {
                        TraceWriter::register_call(self.writer.as_writer_mut(), new_fn_id, vec![]);
                        synthesised_main_call = true;
                    } else if let Some(chain) = chain_from_main(&parent_map, bare)
                        && chain.len() >= 2
                    {
                        // The first asmop ran inside a procedure the
                        // program reaches through a statically unique
                        // `exec` chain from `#main` (the assembler inlined
                        // the callers, so they never surface on their
                        // own).  Enter every frame of the chain, `#main`
                        // included, and keep them on the caller stack so
                        // each closes when control comes back to it.
                        for ancestor in &chain[..chain.len() - 1] {
                            let prefixed = format!("#exec::{}", ancestor);
                            let fid = function_ids.get(&prefixed).copied().unwrap_or_else(|| {
                                let f = TraceWriter::ensure_function_id(
                                    self.writer.as_writer_mut(),
                                    &prefixed,
                                    step_path.as_path(),
                                    Line(step_line as i64),
                                );
                                function_ids.insert(prefixed.clone(), f);
                                f
                            });
                            TraceWriter::register_call(self.writer.as_writer_mut(), fid, vec![]);
                            context_stack.push(prefixed);
                        }
                        TraceWriter::register_call(self.writer.as_writer_mut(), new_fn_id, vec![]);
                        synthesised_chain_leaf = true;
                    }
                }
                if let Some(ref prev_ctx) = prev_context_name {
                    if context_stack.iter().any(|c| c == &context_name) {
                        // Control came back to a frame on the caller stack.  Usually it is the
                        // direct caller, but when that caller was inlined and ended with the
                        // callee (`compute` in `proc.compute exec.outer end`) its own exit never
                        // surfaces, so close every frame above the one control returned to.  Each
                        // closed frame returns the value its callee left on top of the stack.
                        let ret_val = match last_stack_top {
                            Some(i) => ValueRecord::Int {
                                i,
                                type_id: felt_type_id,
                            },
                            None => NONE_VALUE,
                        };
                        while let Some(caller) = context_stack.pop() {
                            TraceWriter::register_return(
                                self.writer.as_writer_mut(),
                                ret_val.clone(),
                            );
                            if caller == context_name {
                                break;
                            }
                        }
                    } else {
                        let caller_invokes_both = context_stack
                            .last()
                            .and_then(|caller| call_graph.get(bare_proc_name(caller)))
                            .map(|callees| {
                                callees.contains(bare_proc_name(prev_ctx))
                                    && callees.contains(bare_proc_name(&context_name))
                            })
                            .unwrap_or(false);
                        let prev_invokes_ctx = call_graph
                            .get(bare_proc_name(prev_ctx))
                            .is_some_and(|callees| callees.contains(bare_proc_name(&context_name)));

                        if caller_invokes_both && !prev_invokes_ctx {
                            let sib_ret = match last_stack_top {
                                Some(v) => ValueRecord::Int {
                                    i: v,
                                    type_id: felt_type_id,
                                },
                                None => NONE_VALUE,
                            };
                            TraceWriter::register_return(self.writer.as_writer_mut(), sib_ret);
                            stage_call_args(
                                self.writer.as_writer_mut(),
                                &last_completed_stack,
                                &state,
                                felt_type_id,
                                &bare_ctx,
                                annotations,
                            );
                            TraceWriter::register_call(
                                self.writer.as_writer_mut(),
                                new_fn_id,
                                vec![],
                            );
                        } else {
                            context_stack.push(prev_ctx.clone());
                            stage_call_args(
                                self.writer.as_writer_mut(),
                                &last_completed_stack,
                                &state,
                                felt_type_id,
                                &bare_ctx,
                                annotations,
                            );
                            TraceWriter::register_call(
                                self.writer.as_writer_mut(),
                                new_fn_id,
                                vec![],
                            );
                        }
                    }
                }
                current_num_locals = proc_locals
                    .get(&context_name)
                    .or_else(|| {
                        context_name
                            .rsplit("::")
                            .next()
                            .and_then(|name| proc_locals.get(name))
                    })
                    .copied()
                    .unwrap_or(0);
                let depth_after = context_stack.len();
                if caller_locals.len() <= depth_before {
                    caller_locals.resize_with(depth_before + 1, BTreeSet::new);
                }
                caller_locals[depth_before] = std::mem::take(&mut active_locals);
                if depth_after < depth_before {
                    active_locals = std::mem::take(&mut caller_locals[depth_after]);
                }
                caller_locals.truncate(depth_after);
                prev_context_name = Some(context_name.clone());
                current_bare_proc = bare_ctx.clone();
                current_is_rust = step_is_rust;
            }

            // -- Emit step on line change OR loop-iteration restart ---------------------
            let cur_loc = (step_path.clone(), step_line);
            let loc_changed = prev_loc.as_ref() != Some(&cur_loc);
            let this_instr = (op_str.to_string(), instr_start);
            let iteration_wrap = !loc_changed && step_instrs.contains(&this_instr);
            if loc_changed || iteration_wrap {
                TraceWriter::register_step(
                    self.writer.as_writer_mut(),
                    step_path.as_path(),
                    Line(step_line as i64),
                );
                prev_loc = Some(cur_loc);
                step_instrs.clear();
                if !corr_emitted
                    && let Some((ref proc_t, ref boundary, ref key, ref show_val, ref var_name)) =
                        annotations.corr_recv
                    && proc_t == &bare_ctx
                {
                    self.writer.mark_correlation(&CorrelationMarker {
                        direction: "recv",
                        boundary,
                        key_value: key,
                        show_value: show_val,
                        description: "",
                        key_text: key,
                        show_text: var_name,
                    });
                    corr_emitted = true;
                }
            }
            step_instrs.push(this_instr);

            // -- Emit stack top values as variables --------------------------------------
            if completes_asmop {
                let stack_depth = state.stack.len().min(4);
                last_completed_stack.clear();
                for i in 0..stack_depth {
                    let felt_val = state.stack[i];
                    let int_val = felt_val.as_int() as i64;
                    last_completed_stack.push(int_val);
                    if !step_is_rust {
                        let name = format!("stack[{}]", i);
                        let value = ValueRecord::Int {
                            i: int_val,
                            type_id: felt_type_id,
                        };
                        TraceWriter::register_variable_with_full_value(
                            self.writer.as_writer_mut(),
                            &name,
                            value,
                        );
                    }
                }
                last_stack_top = last_completed_stack.first().copied();
            }

            if let Some(word) = pending_word.take() {
                register_word(
                    self.writer.as_writer_mut(),
                    word,
                    felt_type_id,
                    word_type_id,
                );
            }

            // -- Drain pending advice-tape read ------------------------------------------
            if let Some((tag, content)) = pending_advice_event.take() {
                TraceWriter::register_special_event(
                    self.writer.as_writer_mut(),
                    EventLogKind::Read,
                    tag,
                    &content,
                );
            }

            // -- Emit local memory slot values -------------------------------------------
            emit_active_locals(
                self.writer.as_writer_mut(),
                &state,
                &active_locals,
                current_num_locals,
                felt_type_id,
                &current_bare_proc,
                annotations,
            );
            if completes_asmop
                && asmop.num_cycles() == 1
                && let Some(slots) = parse_loc_store(op_str)
            {
                active_locals.extend(slots);
                emit_active_locals(
                    self.writer.as_writer_mut(),
                    &state,
                    &active_locals,
                    current_num_locals,
                    felt_type_id,
                    &current_bare_proc,
                    annotations,
                );
            }
        }

        if let Some(ref message) = vm_error {
            eprintln!("Miden VM execution error: {message}");
            TraceWriter::register_special_event(
                self.writer.as_writer_mut(),
                EventLogKind::Error,
                "miden_vm_error",
                message,
            );
        }

        while context_stack.pop().is_some() {
            TraceWriter::register_return(self.writer.as_writer_mut(), NONE_VALUE);
        }

        if synthesised_main_call {
            TraceWriter::register_return(self.writer.as_writer_mut(), NONE_VALUE);
        }
        if synthesised_chain_leaf {
            TraceWriter::register_return(self.writer.as_writer_mut(), NONE_VALUE);
        }

        TraceWriter::register_return(self.writer.as_writer_mut(), NONE_VALUE);

        Ok(())
    }
}

fn stage_call_args(
    writer: &mut dyn TraceWriter,
    last_completed_stack: &[i64],
    state: &VmState,
    felt_type_id: codetracer_trace_types::TypeId,
    bare_proc: &str,
    annotations: &SourceAnnotations,
) {
    let vals: Vec<i64> = if !last_completed_stack.is_empty() {
        last_completed_stack.to_vec()
    } else {
        let arg_depth = state.stack.len().min(4);
        (0..arg_depth)
            .map(|i| state.stack[i].as_int() as i64)
            .collect()
    };
    let has_named_args = (0..4).any(|i| {
        annotations
            .arg_names
            .contains_key(&(bare_proc.to_string(), i))
    });
    for (i, &int_val) in vals.iter().enumerate() {
        let name = if let Some(aname) = annotations.arg_names.get(&(bare_proc.to_string(), i)) {
            aname.clone()
        } else if has_named_args {
            continue;
        } else {
            format!("s{i}")
        };
        let value = ValueRecord::Int {
            i: int_val,
            type_id: felt_type_id,
        };
        let _ = TraceWriter::arg(writer, &name, value);
    }
}

/// Record a loaded Word (top of the operand stack, top first) as the
/// `word` variable of the current step.
fn register_word(
    writer: &mut dyn TraceWriter,
    word: Vec<i64>,
    felt_type_id: codetracer_trace_types::TypeId,
    word_type_id: codetracer_trace_types::TypeId,
) {
    let elements: Vec<ValueRecord> = word
        .into_iter()
        .map(|i| ValueRecord::Int {
            i,
            type_id: felt_type_id,
        })
        .collect();
    TraceWriter::register_variable_with_full_value(
        writer,
        "word",
        ValueRecord::Sequence {
            elements,
            is_slice: false,
            type_id: word_type_id,
        },
    );
}

/// Parse `loc_store.N` from an op string, returning the slot number N.
/// Register `local[N]` (or mapped Rust variable name) for every written slot.
fn emit_active_locals(
    writer: &mut dyn TraceWriter,
    state: &VmState,
    active_locals: &BTreeSet<u32>,
    num_locals: u16,
    felt_type_id: codetracer_trace_types::TypeId,
    bare_proc: &str,
    annotations: &SourceAnnotations,
) {
    if active_locals.is_empty() || num_locals == 0 {
        return;
    }
    let fmp = state.fmp.as_int();
    for &slot in active_locals {
        let offset = num_locals as u64 - slot as u64;
        if fmp < offset {
            continue;
        }
        let target_addr = miden_processor::MemoryAddress::from((fmp - offset) as u32);
        if let Some(&(_, felt_val)) = state.memory.iter().find(|(a, _)| *a == target_addr) {
            let value = ValueRecord::Int {
                i: felt_val.as_int() as i64,
                type_id: felt_type_id,
            };
            let var_name = annotations
                .var_names
                .get(&(bare_proc.to_string(), slot))
                .cloned()
                .unwrap_or_else(|| format!("local[{slot}]"));
            TraceWriter::register_variable_with_full_value(writer, &var_name, value);
        }
    }
}

/// The local slots a local store writes: `loc_store.N` writes slot N,
/// `loc_storew.N` the four slots N..N+4 of the stored Word.
fn parse_loc_store(op: &str) -> Option<std::ops::Range<u32>> {
    if let Some(n) = op.strip_prefix("loc_storew.") {
        let n = n.parse::<u32>().ok()?;
        return Some(n..n.checked_add(4)?);
    }
    op.strip_prefix("loc_store.")
        .and_then(|s| s.parse::<u32>().ok())
        .map(|n| n..n + 1)
}

/// Parse `# advice_stack: V0, V1, V2, ...` declarations from a MASM
/// source.  Returns the comma-separated u64 values in source order so
/// the advice provider's `with_stack_values` pushes them in the same
/// order — i.e. `V0` is the first value `adv_push.1` pops.
///
/// Multiple `# advice_stack:` lines are concatenated (in source
/// order) so a long input can be split across several comment lines.
/// Lines without the prefix are ignored.  Whitespace between commas
/// and around values is permitted; hex literals (`0x...`) are
/// supported alongside decimal literals.
///
/// Public so per-fixture tests can validate the parser independently
/// of the recorder runtime path.
pub fn parse_advice_stack(source: &str) -> Vec<u64> {
    let mut out = Vec::new();
    for line in source.lines() {
        let trimmed = line.trim();
        // Only `# advice_stack:` (or `#advice_stack:`) qualifies.
        // Strip the `#` and surrounding whitespace, then look for
        // the canonical prefix.
        let body = match trimmed.strip_prefix('#') {
            Some(b) => b.trim(),
            None => continue,
        };
        let values_str = match body.strip_prefix("advice_stack:") {
            Some(v) => v.trim(),
            None => continue,
        };
        if values_str.is_empty() {
            continue;
        }
        for token in values_str
            .split(',')
            .map(str::trim)
            .filter(|t| !t.is_empty())
        {
            let parsed = if let Some(hex) = token
                .strip_prefix("0x")
                .or_else(|| token.strip_prefix("0X"))
            {
                u64::from_str_radix(hex, 16).ok()
            } else {
                token.parse::<u64>().ok()
            };
            if let Some(v) = parsed {
                out.push(v);
            }
        }
    }
    out
}

/// Parse `# operand_stack: V0, V1, V2, ...` declarations from a
/// MASM source.  Returns the comma-separated u64 values in source
/// order — `StackInputs::try_from_ints` then reverses them so the
/// LAST declared value ends up on top of the operand stack.
///
/// Multiple `# operand_stack:` lines are concatenated (in source
/// order).  Hex literals (`0x...`) are supported alongside
/// decimal literals.
///
/// Public so per-fixture tests can validate the parser
/// independently of the runtime path.
pub fn parse_operand_stack(source: &str) -> Vec<u64> {
    let mut out = Vec::new();
    for line in source.lines() {
        let trimmed = line.trim();
        let body = match trimmed.strip_prefix('#') {
            Some(b) => b.trim(),
            None => continue,
        };
        let values_str = match body.strip_prefix("operand_stack:") {
            Some(v) => v.trim(),
            None => continue,
        };
        if values_str.is_empty() {
            continue;
        }
        for token in values_str
            .split(',')
            .map(str::trim)
            .filter(|t| !t.is_empty())
        {
            let parsed = if let Some(hex) = token
                .strip_prefix("0x")
                .or_else(|| token.strip_prefix("0X"))
            {
                u64::from_str_radix(hex, 16).ok()
            } else {
                token.parse::<u64>().ok()
            };
            if let Some(v) = parsed {
                out.push(v);
            }
        }
    }
    out
}

/// Parse `# advice_map: <4 key felts>; <value felts>` declarations
/// from a MASM source.  Each declaration's key is an RPO digest
/// (4 felts), and the value is an arbitrary-length felt vector.
/// The semicolon separates the key from the value.  Multiple
/// declarations may appear on different `# advice_map:` lines.
///
/// Returns a vector of `(RpoDigest, Vec<Felt>)` pairs in source
/// order.  Hex literals are supported alongside decimal literals
/// (parsed identically to `parse_advice_stack`).
///
/// Public for per-fixture tests.
pub fn parse_advice_map(source: &str) -> Vec<(miden_core::crypto::hash::RpoDigest, Vec<Felt>)> {
    let mut out = Vec::new();
    for line in source.lines() {
        let trimmed = line.trim();
        let body = match trimmed.strip_prefix('#') {
            Some(b) => b.trim(),
            None => continue,
        };
        let values_str = match body.strip_prefix("advice_map:") {
            Some(v) => v.trim(),
            None => continue,
        };
        if values_str.is_empty() {
            continue;
        }
        let mut parts = values_str.splitn(2, ';');
        let key_str = match parts.next() {
            Some(s) => s.trim(),
            None => continue,
        };
        let val_str = match parts.next() {
            Some(s) => s.trim(),
            None => continue,
        };
        let parse_one = |t: &str| -> Option<u64> {
            if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
                u64::from_str_radix(hex, 16).ok()
            } else {
                t.parse::<u64>().ok()
            }
        };
        let key_felts: Vec<u64> = key_str.split_whitespace().filter_map(parse_one).collect();
        if key_felts.len() != 4 {
            continue;
        }
        let value_felts: Vec<Felt> = val_str
            .split_whitespace()
            .filter_map(parse_one)
            .map(Felt::new)
            .collect();
        let digest = miden_core::crypto::hash::RpoDigest::new([
            Felt::new(key_felts[0]),
            Felt::new(key_felts[1]),
            Felt::new(key_felts[2]),
            Felt::new(key_felts[3]),
        ]);
        out.push((digest, value_felts));
    }
    out
}

/// Parse a `# kernel_module:` block from the source.  The block
/// starts with a `# kernel_module:` line and continues with
/// consecutive `# > <line>` lines whose `<line>` content is
/// concatenated (newline-separated) into the kernel module's MASM
/// source.  The block ends at the first non-`# >` line.  Returns
/// `Some(source)` if a block was found, or `None` otherwise.
///
/// Example:
/// ```text
/// # kernel_module:
/// # > export.kernel_proc
/// # >     push.42
/// # > end
/// ```
///
/// produces the kernel source `"export.kernel_proc\n    push.42\nend"`.
///
/// Public so per-fixture tests can validate the parser independently
/// of the assembler path.
pub fn parse_kernel_module(source: &str) -> Option<String> {
    let mut lines = source.lines();
    while let Some(line) = lines.next() {
        let trimmed = line.trim();
        let body = match trimmed.strip_prefix('#') {
            Some(b) => b.trim(),
            None => continue,
        };
        if body == "kernel_module:" {
            // Collect continuation lines until the first non-`# >` line.
            let mut out = String::new();
            for cont in lines.by_ref() {
                let ct = cont.trim();
                let body = match ct.strip_prefix('#') {
                    Some(b) => b,
                    None => break,
                };
                let rest = match body.trim_start().strip_prefix('>') {
                    Some(r) => r,
                    None => break,
                };
                // Preserve the line's content after the `>` marker;
                // strip a single leading space (the convention is
                // `# > <code>`).
                let content = rest.strip_prefix(' ').unwrap_or(rest);
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(content);
            }
            if !out.is_empty() {
                return Some(out);
            }
        }
    }
    None
}

/// Parse `# merkle_tree: <leaves>` declarations from the source.
/// Each declaration carries the leaf words for one Merkle tree as
/// space-separated felts grouped 4-per-leaf, with leaves separated
/// by `;`.  Example:
///
/// ```text
/// # merkle_tree: 1 0 0 0 ; 2 0 0 0 ; 3 0 0 0 ; 4 0 0 0
/// ```
///
/// declares a single 4-leaf tree.  Multiple `# merkle_tree:` lines
/// declare multiple trees (each independent).  All trees are
/// materialised into a single `MerkleStore` extended into the
/// advice provider.  The number of leaves per tree must be a power
/// of two and >= 2 (Miden's `MerkleTree::new` rejects otherwise).
///
/// Public so per-fixture tests can validate the parser against the
/// reference Merkle root computed offline.
pub fn parse_merkle_trees(source: &str) -> Vec<Vec<Word>> {
    let mut out = Vec::new();
    for line in source.lines() {
        let trimmed = line.trim();
        let body = match trimmed.strip_prefix('#') {
            Some(b) => b.trim(),
            None => continue,
        };
        let values_str = match body.strip_prefix("merkle_tree:") {
            Some(v) => v.trim(),
            None => continue,
        };
        if values_str.is_empty() {
            continue;
        }
        let mut leaves = Vec::new();
        for leaf_str in values_str
            .split(';')
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let elems: Vec<u64> = leaf_str
                .split_whitespace()
                .filter_map(|t| {
                    if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
                        u64::from_str_radix(hex, 16).ok()
                    } else {
                        t.parse::<u64>().ok()
                    }
                })
                .collect();
            if elems.len() != 4 {
                continue;
            }
            let word: Word = [
                Felt::new(elems[0]),
                Felt::new(elems[1]),
                Felt::new(elems[2]),
                Felt::new(elems[3]),
            ];
            leaves.push(word);
        }
        if leaves.len() >= 2 && leaves.len().is_power_of_two() {
            out.push(leaves);
        }
    }
    out
}

/// Compute the RPO root of a Merkle tree built from the given
/// leaves — used by fixture tests to assert the post-`mtree_set`
/// reference root without reproducing the RPO computation by hand.
/// Returns the root as four felts in the canonical Miden ordering
/// (the same order that `mtree_*` ops surface on the operand
/// stack).  Public for direct test use.
pub fn merkle_tree_root_felts(leaves: &[Word]) -> Result<[u64; 4]> {
    let tree = MerkleTree::new(leaves)
        .map_err(|e| eyre!("merkle_tree_root_felts: invalid leaves: {e}"))?;
    let root = tree.root();
    let elems: [Felt; 4] = root.into();
    Ok([
        elems[0].as_int(),
        elems[1].as_int(),
        elems[2].as_int(),
        elems[3].as_int(),
    ])
}

/// Returns `Some(n)` for `adv_push.N` ops where N is the count of
/// felts being lifted from the advice stack to the operand stack.
/// Returns `None` for any other op.  The recorder uses this to tag
/// advice-stack reads with a structured `EventLogKind::Read` event
/// carrying the read offset and value(s) — parallel to the
/// `EventLogKind::Error` routing used for failed assertions.
fn parse_adv_push_count(op: &str) -> Option<u32> {
    op.strip_prefix("adv_push.")
        .and_then(|s| s.parse::<u32>().ok())
}

/// Returns true if the op string is `adv_loadw` -- the advice-stack
/// word-load (pops 4 felts from advice stack, overwrites the top
/// word of the operand stack).
fn is_adv_loadw(op: &str) -> bool {
    op == "adv_loadw"
}

/// Returns true if the op string is an advice-map lookup, which pushes
/// the map entry keyed by the operand-stack top word onto the advice
/// stack.
fn is_advice_map_lookup(op: &str) -> bool {
    op == "adv.push_mapval" || op == "adv.push_mapvaln"
}

/// The `advice_lookup` event content for a lookup whose key is the
/// operand-stack top word.  The values are the declared entry for the key
/// (the last declaration wins, as in the advice provider) unless the key
/// is undeclared or `map_written` says an `adv.insert_*` changed the map
/// at run time; then the content says `values=unknown`.
fn advice_lookup_content(
    state: &VmState,
    advice_map: &[(miden_core::crypto::hash::RpoDigest, Vec<Felt>)],
    map_written: bool,
) -> String {
    // The stack holds a Word's last element on top.
    let key_elements: [Felt; 4] = [
        state.stack[3],
        state.stack[2],
        state.stack[1],
        state.stack[0],
    ];
    let key = miden_core::crypto::hash::RpoDigest::new(key_elements);
    let key_text: Vec<String> = (0..4)
        .map(|i| (state.stack[i].as_int() as i64).to_string())
        .collect();
    let declared = advice_map.iter().rfind(|(k, _)| *k == key);
    match declared {
        Some((_, values)) if !map_written => {
            let value_text: Vec<String> = values
                .iter()
                .map(|v| (v.as_int() as i64).to_string())
                .collect();
            format!(
                "advice_lookup key=[{}] count={} values=[{}]",
                key_text.join(", "),
                values.len(),
                value_text.join(", ")
            )
        }
        _ => format!("advice_lookup key=[{}] values=unknown", key_text.join(", ")),
    }
}

/// Returns true if the op string is a Word-level memory access: a load
/// (`mem_loadw`, `mem_loadw.<addr>`, `loc_loadw.<slot>`), which leaves
/// the loaded Word on top of the operand stack, or a store
/// (`mem_storew`, `mem_storew.<addr>`, `loc_storew.<slot>`), which
/// writes the top Word and leaves it there.  After such an op, the top
/// four stack felts are the Word that was read or written, and the
/// recorder surfaces them as a `ValueRecord::Sequence` (the Miden
/// compound value analogous to a Cairo felt-word, a Move struct, or an
/// EVM 256-bit word).
fn is_word_access(op: &str) -> bool {
    ["mem_loadw", "loc_loadw", "mem_storew", "loc_storew"]
        .iter()
        .any(|base| op == *base || op.strip_prefix(base).is_some_and(|r| r.starts_with('.')))
}

/// Whether the cycle that ran `op` inside (or just after) `asmop`'s window
/// was inserted by the processor rather than being one of the
/// instruction's own operations.  `RESPAN` is never emitted by an
/// instruction.  miden-assembly 0.14 emits `NOOP` only as the whole
/// one-operation expansion of an instruction (`nop`, `exp.1`, and in
/// debug mode `breakpoint`; `add.0`, `mul.1`, a rotate or shift by 0 and
/// similar identities emit a `NOOP` too but carry no asmop of their
/// own), so a `NOOP` inside a longer instruction's window is a
/// group-boundary or batch-padding cycle.
fn is_inserted_cycle(op: Option<&Operation>, asmop: &AsmOpInfo) -> bool {
    match op {
        Some(Operation::Respan) => true,
        Some(Operation::Noop) => asmop.num_cycles() > 1,
        _ => false,
    }
}

/// Where the Word an instruction produces sits on the operand stack
/// once it completes, for the instructions whose result the recorder
/// surfaces as a `word` value: Word memory accesses (see
/// [`is_word_access`]) and the RPO hash instructions.  `hash` and
/// `hmerge` leave their digest on top.  `hperm` leaves the whole
/// 12-felt state, top first; RPO's digest is the state's
/// `DIGEST_RANGE` (elements 4..8), the second word from the top, which
/// stdlib's `squeeze_digest` (`dropw swapw dropw`) keeps.
fn recorded_word_position(op: &str) -> Option<usize> {
    match op {
        "hash" | "hmerge" => Some(0),
        "hperm" => Some(4),
        _ if is_word_access(op) => Some(0),
        _ => None,
    }
}

/// Distinguishes the three Miden procedure-invocation forms:
///
/// * `Exec`    — `exec.X`     (inline expansion, same memory context)
/// * `Call`    — `call.X`     (cross-context call, fresh memory context)
/// * `SysCall` — `syscall.X`  (kernel-procedure call)
///
/// The recorder uses this kind tag to label call_entry events so
/// the calltrace pane can distinguish a logical inline call from
/// a true cross-context boundary -- matching the Cairo
/// `ContractCall`/`LibraryCall` distinction and the EVM
/// `CALL`/`STATICCALL`/`DELEGATECALL` distinction surfaced by
/// peer recorders.
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash)]
pub enum CallKind {
    Exec,
    Call,
    SysCall,
}

impl CallKind {
    pub fn as_tag(&self) -> &'static str {
        match self {
            CallKind::Exec => "Exec",
            CallKind::Call => "Call",
            CallKind::SysCall => "SysCall",
        }
    }
}

/// Whitespace-separated MASM tokens with comments removed.
///
/// In miden-assembly 0.14 a `#` starts a comment through the end of the
/// line, including a `#!` documentation comment. `#` inside a quoted
/// identifier or string (`"..."`) is ordinary text; a quoted span may
/// contain spaces and escaped quotes. Unclosed quotes consume the rest
/// of the line and do not panic.
fn masm_tokens(source: &str) -> Vec<&str> {
    let bytes = source.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'#' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        let start = i;
        if b == b'"' {
            i += 1;
            while i < bytes.len() {
                match bytes[i] {
                    b'\\' => {
                        i += 1;
                        if i < bytes.len() && bytes[i] != b'\n' {
                            i += 1;
                        }
                    }
                    b'"' => {
                        i += 1;
                        break;
                    }
                    b'\n' => break,
                    _ => i += 1,
                }
            }
            tokens.push(&source[start..i]);
            continue;
        }
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'#' {
            i += 1;
        }
        tokens.push(&source[start..i]);
    }
    tokens
}

/// True when `tok` opens a block that 0.14 closes with `end`.
fn masm_opens_block(tok: &str) -> bool {
    tok == "begin"
        || tok.starts_with("proc.")
        || tok.starts_with("export.")
        || tok.starts_with("if.")
        || tok.starts_with("while.")
        || tok.starts_with("repeat.")
}

/// Bare procedure name declared by `proc.NAME`, `export.NAME`, or `begin`.
fn masm_declared_proc_name(tok: &str) -> Option<&str> {
    if tok == "begin" {
        return Some("#main");
    }
    let rest = tok
        .strip_prefix("proc.")
        .or_else(|| tok.strip_prefix("export."))?;
    let name = rest.split('.').next().unwrap_or(rest);
    if name.is_empty() { None } else { Some(name) }
}

/// Walk MASM tokens, tracking block depth so `end` closes a procedure
/// only at that procedure's own depth. `visit` receives the procedure
/// that currently owns the token (`None` at module level) and the token.
/// Unbalanced `end` tokens are ignored.
fn walk_masm_tokens<'a>(source: &'a str, mut visit: impl FnMut(Option<&str>, &'a str)) {
    let mut depth: usize = 0;
    let mut current: Option<String> = None;
    for tok in masm_tokens(source) {
        if depth == 0 {
            if let Some(name) = masm_declared_proc_name(tok) {
                current = Some(name.to_string());
                depth = 1;
                visit(current.as_deref(), tok);
            } else {
                visit(None, tok);
            }
            continue;
        }
        if masm_opens_block(tok) {
            depth = depth.saturating_add(1);
            visit(current.as_deref(), tok);
            continue;
        }
        if tok == "end" {
            visit(current.as_deref(), tok);
            depth = depth.saturating_sub(1);
            if depth == 0 {
                current = None;
            }
            continue;
        }
        visit(current.as_deref(), tok);
    }
}

fn call_from_token(tok: &str) -> Option<(CallKind, &str)> {
    if let Some(c) = tok.strip_prefix("syscall.") {
        Some((CallKind::SysCall, c))
    } else if let Some(c) = tok.strip_prefix("call.") {
        Some((CallKind::Call, c))
    } else {
        tok.strip_prefix("exec.").map(|c| (CallKind::Exec, c))
    }
}

/// Static parse of (caller -> callee -> CallKind) from MASM source.
/// Public for direct testing of the kind-detection logic
/// independently of the recorder's runtime path -- the runtime
/// trace still emits a single call_entry per call boundary; the
/// kind tag is exposed via `parse_call_kinds` so external tools
/// (and the per-fixture strict tests) can join the static kind
/// metadata onto the runtime call sequence.
pub fn parse_call_kinds(source: &str) -> HashMap<String, HashMap<String, CallKind>> {
    let mut graph: HashMap<String, HashMap<String, CallKind>> = HashMap::new();
    walk_masm_tokens(source, |current, tok| {
        if let Some(name) = masm_declared_proc_name(tok)
            && current == Some(name)
        {
            graph.entry(name.to_string()).or_default();
        }
        if let Some(parent) = current
            && let Some((kind, callee)) = call_from_token(tok)
        {
            let bare = callee.rsplit("::").next().unwrap_or(callee);
            graph
                .entry(parent.to_string())
                .or_default()
                .insert(bare.to_string(), kind);
        }
    });
    graph
}

/// Parse procedure declarations from MASM source to extract num_locals.
///
/// Returns a map from procedure name to num_locals.
/// Handles declarations like `proc.name.N` where N is the number of locals.
fn parse_proc_locals(source: &str) -> HashMap<String, u16> {
    let mut result = HashMap::new();
    walk_masm_tokens(source, |_current, tok| {
        if !(tok.starts_with("proc.") || tok.starts_with("export.")) {
            return;
        }
        // Format: proc.name.N or export.name.N
        let parts: Vec<&str> = tok.split('.').collect();
        if parts.len() >= 3 {
            let name = parts[1];
            if let Ok(num_locals) = parts[2].parse::<u16>() {
                result.insert(name.to_string(), num_locals);
            }
        }
    });
    result
}

/// Parse the MASM call-graph: for each procedure body (and the implicit
/// `#main` begin block), record the set of procedures it invokes via
/// `exec.X`, `call.X`, or `syscall.X`.
///
/// This is used by the recorder's call/return detection to disambiguate
/// "deeper call" (current logic) from "sibling-after-return" — when a
/// context transition `prev → ctx` happens with the current call stack's
/// top (the caller) known to invoke BOTH `prev` and `ctx`, it must be a
/// sibling transition (the assembler skipped the intermediate return-to-
/// parent boundary).  Without this signal the recorder would push `prev`
/// onto the call stack and emit a `register_call(ctx)`, mis-nesting the
/// trace.  See `test_control_flow_call_exit_strict_lifo`.
///
/// Procedure names are stored as bare identifiers (without the
/// `#exec::` prefix the runtime adds); callers must strip that prefix
/// before looking up.
fn parse_call_graph(source: &str) -> HashMap<String, HashSet<String>> {
    let mut graph: HashMap<String, HashSet<String>> = HashMap::new();
    walk_masm_tokens(source, |current, tok| {
        if let Some(name) = masm_declared_proc_name(tok)
            && current == Some(name)
        {
            graph.entry(name.to_string()).or_default();
        }
        if let Some(parent) = current
            && let Some((_, callee)) = call_from_token(tok)
        {
            let bare = callee.rsplit("::").next().unwrap_or(callee);
            graph
                .entry(parent.to_string())
                .or_default()
                .insert(bare.to_string());
        }
    });
    graph
}

/// Strip the runtime's `#exec::` prefix from a context name so it can be
/// looked up in the source-parsed call graph.
fn bare_proc_name(context_name: &str) -> &str {
    context_name.rsplit("::").next().unwrap_or(context_name)
}

/// Invert a call graph into a parent map: child -> parent (the unique
/// procedure that invokes `child` via `exec.child`).  Returns `None`
/// for the entry's parent if the child has no caller in the source, or
/// if it has multiple callers (in which case the static chain is
/// ambiguous and we skip the chain-synthesis).
fn build_parent_map(
    call_graph: &HashMap<String, HashSet<String>>,
) -> HashMap<String, Option<String>> {
    let mut parents: HashMap<String, Vec<String>> = HashMap::new();
    for (caller, callees) in call_graph {
        for callee in callees {
            parents
                .entry(callee.clone())
                .or_default()
                .push(caller.clone());
        }
    }
    let mut result = HashMap::new();
    for (child, callers) in parents {
        if callers.len() == 1 {
            result.insert(child, Some(callers.into_iter().next().unwrap()));
        } else {
            result.insert(child, None);
        }
    }
    result
}

/// Walk the parent chain back to `#main` from a given procedure.
/// Returns the chain in OUTERMOST-FIRST order, e.g. for nested_calls
/// `chain_from_main("inner") = ["#main", "compute", "outer", "middle",
/// "inner"]`.  Returns `None` when the chain is ambiguous (a child has
/// multiple callers) or doesn't reach `#main` — the recorder then
/// falls back to its observation-driven path.
fn chain_from_main(parents: &HashMap<String, Option<String>>, leaf: &str) -> Option<Vec<String>> {
    let mut chain = vec![leaf.to_string()];
    let mut current = leaf.to_string();
    // Bound the loop so a malformed source can't make us spin forever.
    for _ in 0..256 {
        match parents.get(&current) {
            Some(Some(parent)) => {
                if parent == "#main" {
                    chain.push(parent.clone());
                    chain.reverse();
                    return Some(chain);
                }
                chain.push(parent.clone());
                current = parent.clone();
            }
            _ => return None,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_recorded_word_position() {
        assert_eq!(recorded_word_position("hash"), Some(0));
        assert_eq!(recorded_word_position("hmerge"), Some(0));
        assert_eq!(recorded_word_position("hperm"), Some(4));
        assert_eq!(recorded_word_position("mem_storew.100"), Some(0));
        assert_eq!(recorded_word_position("loc_loadw.0"), Some(0));
        assert_eq!(recorded_word_position("mem_store.100"), None);
        assert_eq!(recorded_word_position("mem_storewx"), None);
        assert_eq!(recorded_word_position("add"), None);
    }

    #[test]
    fn test_parse_loc_store() {
        assert_eq!(parse_loc_store("loc_store.0"), Some(0..1));
        assert_eq!(parse_loc_store("loc_store.3"), Some(3..4));
        assert_eq!(parse_loc_store("loc_store.42"), Some(42..43));
        assert_eq!(parse_loc_store("loc_storew.4"), Some(4..8));
        assert_eq!(parse_loc_store("loc_loadw.0"), None);
        assert_eq!(parse_loc_store("loc_load.0"), None);
        assert_eq!(parse_loc_store("push.10"), None);
        assert_eq!(parse_loc_store("add"), None);
    }

    #[test]
    fn test_source_annotations_parse_empty_without_file_directives() {
        let ann = SourceAnnotations::parse("begin\n  push.1\n  push.2\n  add\nend\n");
        assert!(!ann.is_active());
        assert!(ann.entry.is_none());
        assert!(ann.fn_decls.is_empty());
        assert!(ann.line_map.is_empty());
    }

    #[test]
    fn test_source_annotations_parse_directives_and_inline_src() {
        let src = "\
# @file rs=/app/src/lib.rs
# @entry rs:12
# @fn compute rs:20 crate::compute
# @arg compute 0=amount
# @var compute 1=fee
# @corr_recv compute rpc tx-1 42 amount
proc.compute.2
  loc_store.1 # @src rs:24
end
";
        let ann = SourceAnnotations::parse(src);
        assert!(ann.is_active());
        assert_eq!(ann.entry, Some((PathBuf::from("/app/src/lib.rs"), 12)));
        assert_eq!(
            ann.fn_decls.get("compute"),
            Some(&(
                PathBuf::from("/app/src/lib.rs"),
                20,
                "crate::compute".to_string()
            ))
        );
        assert_eq!(
            ann.arg_names.get(&("compute".to_string(), 0)),
            Some(&"amount".to_string())
        );
        assert_eq!(
            ann.var_names.get(&("compute".to_string(), 1)),
            Some(&"fee".to_string())
        );
        assert_eq!(
            ann.corr_recv,
            Some((
                "compute".to_string(),
                "rpc".to_string(),
                "tx-1".to_string(),
                "42".to_string(),
                "amount".to_string()
            ))
        );
        assert_eq!(
            ann.line_map.get(&8),
            Some(&(PathBuf::from("/app/src/lib.rs"), 24))
        );
    }
}
