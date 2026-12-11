//! The `# <directive>:` comment headers a MASM fixture uses to declare
//! its inputs, read by the public parsers in `tracer`.

use codetracer_miden_recorder::tracer::{parse_merkle_trees, parse_operand_stack};

/// `# operand_stack:` values come back in source order, decimal and hex
/// alike, with several declaration lines concatenated; lines without
/// the directive are ignored.
#[test]
fn test_parse_operand_stack_declared_values_in_source_order() {
    let source = "# operand_stack: 1, 0x10, 3\n\
                  # some other comment\n\
                  #operand_stack: 0X2a,  7 ,\n\
                  begin\n    push.1 drop\nend\n";
    assert_eq!(parse_operand_stack(source), vec![1, 16, 3, 42, 7]);
}

/// A source without the directive declares no operand stack, so the
/// recorder keeps the VM's default inputs.
#[test]
fn test_parse_operand_stack_absent_is_empty() {
    assert_eq!(
        parse_operand_stack("# operand_stack:\nbegin\n    push.1 drop\nend\n"),
        Vec::<u64>::new()
    );
    assert_eq!(
        parse_operand_stack("begin\n    push.1 drop\nend\n"),
        Vec::<u64>::new()
    );
}

/// A `# merkle_tree:` declaration is a tree only when it has a power of
/// two leaves, and at least two; any other leaf count declares nothing.
#[test]
fn test_parse_merkle_trees_requires_power_of_two_leaves_of_at_least_two() {
    let one_leaf = "# merkle_tree: 1 0 0 0\n";
    assert!(
        parse_merkle_trees(one_leaf).is_empty(),
        "one leaf is not a tree"
    );

    let three_leaves = "# merkle_tree: 1 0 0 0 ; 2 0 0 0 ; 3 0 0 0\n";
    assert!(
        parse_merkle_trees(three_leaves).is_empty(),
        "three leaves are not a power of two"
    );

    let two_leaves = "# merkle_tree: 1 0 0 0 ; 2 0 0 0\n";
    assert_eq!(
        parse_merkle_trees(two_leaves).len(),
        1,
        "two leaves are a tree"
    );
}
