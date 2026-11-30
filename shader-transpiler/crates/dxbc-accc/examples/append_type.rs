//! M3-D3 acceptance example: append a 7-parameter `i32` FUNCTION type,
//! declare `dx.op.atomicCompareExchange.i32` against it, and insert a real
//! 7-argument `INST_CALL`.

use dxbc_accc::bitstream::{
    Bitstream, CALL_EXPLICIT_TYPE, CallOperands, InsertPosition, InsertedValueSemantics,
    RecordTarget,
};
use dxbc_accc::dxil_bitcode::inspect_bitcode_report;

fn main() {
    let fixture = include_bytes!("../tests/fixtures/dxc_atomic64_buffer.bc");
    let baseline = inspect_bitcode_report(fixture).expect("baseline report");
    println!("[baseline] bytes={} report={baseline:?}", fixture.len());

    let mut stream = Bitstream::parse(fixture).expect("parse baseline");
    // TYPE 3 is `i32`. Append `i32 (i32 x 7)`.
    let type_id = stream
        .append_function_type(3, &[3; 7])
        .expect("append the 7-parameter i32 FUNCTION type");
    println!(
        "[type] new FUNCTION type index={type_id}, bytes={}",
        stream.as_bytes().len()
    );

    stream
        .declare_function("dx.op.atomicCompareExchange.i32", type_id, 7)
        .expect("declare the CAS intrinsic");
    println!("[declare] bytes={}", stream.as_bytes().len());

    // Insert a real CAS INST_CALL before the module's first INST_CALL.
    let call_index = stream
        .records()
        .enumerate()
        .find(|(_, record)| record.code == 34)
        .map(|(index, _)| index)
        .expect("an INST_CALL");
    let inst_num = stream.inst_num_at(call_index).expect("inst_num");
    let callee_value_id = stream
        .records()
        .filter(|record| record.block_id == Some(8) && record.code == 8)
        .count() as u64
        - 1;
    let target = stream
        .records()
        .nth(call_index)
        .map(|record| RecordTarget {
            block_id: record.block_id,
            code: record.code,
            occurrence: record.occurrence,
        })
        .expect("target");
    // 7 args, each a back-relative reference to a value the module already
    // has. The fixture's own atomicBinOp call names value IDs 21, 34, 9 and
    // 15; reusing those keeps every pop_value resolvable while the point of
    // the test stays the arity and the record shape.
    let args: Vec<u64> = [21u64, 34, 9, 15, 9, 15, 9]
        .iter()
        .map(|id| inst_num - id)
        .collect();
    let insertion = stream
        .insert_call(
            target,
            InsertPosition::Before,
            CallOperands {
                attr: 0,
                cc: CALL_EXPLICIT_TYPE,
                function_type_id: type_id,
                callee_raw: inst_num - callee_value_id,
                args: &args,
            },
            InsertedValueSemantics::DefinesValues {
                count: 1,
                first_value_id: inst_num,
            },
        )
        .expect("insert the 7-argument CAS INST_CALL");
    println!(
        "[call] inserted at {:?}, bytes={}",
        insertion.record,
        stream.as_bytes().len()
    );

    stream.assert_span_coverage().expect("coverage");
    let bytes = stream.into_bytes();
    std::fs::write("/tmp/cas-seven-args.bc", &bytes).expect("write");
    let reparsed = Bitstream::parse(&bytes).expect("reparse");
    reparsed.assert_span_coverage().expect("coverage");
    assert_eq!(reparsed.into_bytes(), bytes, "round-trip");
    let report = inspect_bitcode_report(&bytes).expect("reader report");
    println!("[call] report={report:?}");
    println!("[call] round-trip byte-identical, span coverage holds");
}
