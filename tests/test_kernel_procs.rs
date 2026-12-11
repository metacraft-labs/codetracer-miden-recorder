//! Kernel procedure classification (`kernel_procs`).
//!
//! A kernel procedure is a transaction setup/teardown procedure, shown
//! as `[kernel:setup] <short_name>`, when its short name mentions the
//! prologue or the epilogue, or when it lives under `#sys::`.  Each of
//! the three reasons is enough on its own.

use codetracer_miden_recorder::kernel_procs::{kernel_proc_info, procedure_display_name};

#[test]
fn test_prologue_in_short_name_alone_marks_setup() {
    let info = kernel_proc_info("miden::kernel::tx_prologue").expect("kernel procedure");
    assert_eq!(info.short_name, "tx_prologue");
    assert!(
        info.is_prologue,
        "a `prologue` short name is setup: {info:?}"
    );
    assert_eq!(
        procedure_display_name("miden::kernel::tx_prologue"),
        "[kernel:setup] tx_prologue"
    );
}

#[test]
fn test_epilogue_in_short_name_alone_marks_setup() {
    let info = kernel_proc_info("miden::tx::finalize_epilogue").expect("kernel procedure");
    assert!(
        info.is_prologue,
        "an `epilogue` short name is setup: {info:?}"
    );
    assert_eq!(
        procedure_display_name("miden::tx::finalize_epilogue"),
        "[kernel:setup] finalize_epilogue"
    );
}

#[test]
fn test_sys_namespace_alone_marks_setup() {
    let info = kernel_proc_info("#sys::init_vault").expect("kernel procedure");
    assert_eq!(info.short_name, "init_vault");
    assert!(info.is_prologue, "a `#sys::` procedure is setup: {info:?}");
    assert_eq!(
        procedure_display_name("#sys::init_vault"),
        "[kernel:setup] init_vault"
    );
}

#[test]
fn test_other_kernel_procedures_are_not_setup() {
    let info = kernel_proc_info("#kernel::account_get_id").expect("kernel procedure");
    assert!(!info.is_prologue, "{info:?}");
    assert_eq!(
        procedure_display_name("#kernel::account_get_id"),
        "[kernel] account_get_id"
    );
}
