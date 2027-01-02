use crate::helpers::*;

#[test]
fn test_break_stops_loop_runtime() {
    for opt_level in 0..=3 {
        let bytecode = compile_contract_opt("examples/tests/test_loop_control.edge", opt_level);
        let mut evm = EvmHandle::new(bytecode);

        let break_result = evm.call(calldata(selector("break_loop()"), &[]));
        assert!(break_result.success, "break_loop reverted at O{opt_level}");
        assert_eq!(
            decode_u256(&break_result.output),
            3,
            "break_loop at O{opt_level}"
        );
    }
}

#[test]
fn test_continue_skips_remaining_loop_body() {
    for opt_level in 0..=3 {
        let bytecode = compile_contract_opt("examples/tests/test_loop_control.edge", opt_level);
        let mut evm = EvmHandle::new(bytecode);

        let continue_result = evm.call(calldata(selector("continue_loop()"), &[]));
        assert!(
            continue_result.success,
            "continue_loop reverted at O{opt_level}"
        );
        assert_eq!(
            continue_result.output.len(),
            32,
            "continue_loop returned {} bytes at O{opt_level}",
            continue_result.output.len()
        );
        assert_eq!(
            decode_u256(&continue_result.output),
            12,
            "continue_loop at O{opt_level}"
        );
    }
}

#[test]
fn test_for_loop_control_runtime() {
    for opt_level in 0..=3 {
        let bytecode = compile_contract_opt("examples/tests/test_loop_control.edge", opt_level);
        let mut evm = EvmHandle::new(bytecode);

        let break_result = evm.call(calldata(selector("for_break_loop()"), &[]));
        assert!(
            break_result.success,
            "for_break_loop reverted at O{opt_level}"
        );
        assert_eq!(
            decode_u256(&break_result.output),
            3,
            "for_break_loop at O{opt_level}"
        );

        let continue_result = evm.call(calldata(selector("for_continue_loop()"), &[]));
        assert!(
            continue_result.success,
            "for_continue_loop reverted at O{opt_level}"
        );
        assert_eq!(
            decode_u256(&continue_result.output),
            8,
            "for_continue_loop at O{opt_level}"
        );
    }
}

#[test]
fn test_do_while_loop_control_runtime() {
    for opt_level in 0..=3 {
        let bytecode = compile_contract_opt("examples/tests/test_loop_control.edge", opt_level);
        let mut evm = EvmHandle::new(bytecode);

        let break_result = evm.call(calldata(selector("do_while_break_loop()"), &[]));
        assert!(
            break_result.success,
            "do_while_break_loop reverted at O{opt_level}"
        );
        assert_eq!(
            decode_u256(&break_result.output),
            3,
            "do_while_break_loop at O{opt_level}"
        );

        let continue_result = evm.call(calldata(selector("do_while_continue_loop()"), &[]));
        assert!(
            continue_result.success,
            "do_while_continue_loop reverted at O{opt_level}"
        );
        assert_eq!(
            decode_u256(&continue_result.output),
            12,
            "do_while_continue_loop at O{opt_level}"
        );
    }
}

#[test]
fn test_infinite_loop_control_runtime() {
    for opt_level in 0..=3 {
        let bytecode = compile_contract_opt("examples/tests/test_loop_control.edge", opt_level);
        let mut evm = EvmHandle::new(bytecode);

        let result = evm.call(calldata(selector("loop_break_continue_loop()"), &[]));
        assert!(
            result.success,
            "loop_break_continue_loop reverted at O{opt_level}, gas used {}",
            result.gas_used
        );
        assert_eq!(
            decode_u256(&result.output),
            3,
            "loop_break_continue_loop at O{opt_level}"
        );
    }
}

#[test]
fn test_parallel_o1_compiles_produce_identical_bytecode() {
    use std::sync::{Arc, Barrier};

    let barrier = Arc::new(Barrier::new(4));
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                compile_contract_opt("examples/tests/test_loop_control.edge", 1)
            })
        })
        .collect();
    let bytecodes: Vec<_> = handles
        .into_iter()
        .map(|handle| handle.join().expect("parallel compilation panicked"))
        .collect();

    for (index, bytecode) in bytecodes.iter().enumerate().skip(1) {
        if bytecode != &bytecodes[0] {
            let first_difference = bytecode
                .iter()
                .zip(&bytecodes[0])
                .position(|(left, right)| left != right)
                .unwrap_or(bytecode.len().min(bytecodes[0].len()));
            let start = first_difference.saturating_sub(350);
            panic!(
                "O1 compilation {index} differed at byte {first_difference} (lengths {} and {}).\nBaseline:\n{:?}\nOutput:\n{:?}",
                bytecode.len(),
                bytecodes[0].len(),
                &bytecodes[0][start..bytecodes[0].len().min(first_difference + 700)],
                &bytecode[start..bytecode.len().min(first_difference + 700)]
            );
        }
    }
}

#[test]
fn test_nested_break_targets_innermost_loop() {
    for opt_level in 0..=3 {
        let bytecode = compile_contract_opt("examples/tests/test_loop_control.edge", opt_level);
        let mut evm = EvmHandle::new(bytecode);

        let result = evm.call(calldata(selector("nested_break_loop()"), &[]));
        assert!(result.success, "nested_break_loop reverted at O{opt_level}");
        assert_eq!(
            decode_u256(&result.output),
            3,
            "nested_break_loop at O{opt_level}"
        );
    }
}

#[test]
fn test_direct_loop_items_transfer_control() {
    for opt_level in 0..=3 {
        let bytecode = compile_contract_opt("examples/tests/test_loop_control.edge", opt_level);
        let mut evm = EvmHandle::new(bytecode);

        for (signature, expected) in [("direct_break_loop()", 0), ("direct_continue_loop()", 0)] {
            let result = evm.call(calldata(selector(signature), &[]));
            assert!(result.success, "{signature} reverted at O{opt_level}");
            assert_eq!(
                decode_u256(&result.output),
                expected,
                "{signature} at O{opt_level}"
            );
        }
    }
}

#[test]
fn test_transient_storage_loop_control() {
    for opt_level in 0..=3 {
        let bytecode = compile_contract_opt("examples/tests/test_loop_control.edge", opt_level);
        let mut evm = EvmHandle::new(bytecode);

        let result = evm.call(calldata(selector("transient_break_loop()"), &[]));
        assert!(
            result.success,
            "transient_break_loop reverted at O{opt_level}"
        );
        assert_eq!(
            decode_u256(&result.output),
            3,
            "transient_break_loop at O{opt_level}"
        );
    }
}

#[test]
fn test_inline_helper_control_does_not_escape_caller_loop() {
    for opt_level in 0..=3 {
        let bytecode = compile_contract_opt("examples/tests/test_loop_control.edge", opt_level);
        let mut evm = EvmHandle::new(bytecode);

        let result = evm.call(calldata(selector("inline_helper_control_loop()"), &[]));
        assert!(
            result.success,
            "inline_helper_control_loop reverted at O{opt_level}"
        );
        assert_eq!(
            decode_u256(&result.output),
            9,
            "inline_helper_control_loop at O{opt_level}"
        );
    }
}

#[test]
fn test_nested_continue_targets_innermost_loop() {
    for opt_level in 0..=3 {
        let bytecode = compile_contract_opt("examples/tests/test_loop_control.edge", opt_level);
        let mut evm = EvmHandle::new(bytecode);

        let result = evm.call(calldata(selector("nested_continue_loop()"), &[]));
        assert!(
            result.success,
            "nested_continue_loop reverted at O{opt_level}"
        );
        assert_eq!(
            decode_u256(&result.output),
            6,
            "nested_continue_loop at O{opt_level}"
        );
    }
}

#[test]
fn test_loop_local_cleanup_on_break_and_continue() {
    for opt_level in 0..=3 {
        let bytecode = compile_contract_opt("examples/tests/test_loop_control.edge", opt_level);
        let mut evm = EvmHandle::new(bytecode);

        for (signature, expected) in [("local_break_loop()", 1), ("local_continue_loop()", 8)] {
            let result = evm.call(calldata(selector(signature), &[]));
            assert!(result.success, "{signature} reverted at O{opt_level}");
            assert_eq!(
                decode_u256(&result.output),
                expected,
                "{signature} at O{opt_level}"
            );
        }
    }
}
