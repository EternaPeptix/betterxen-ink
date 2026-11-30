//! M3-D3 acceptance example: declare three intrinsics on
//! `dxc_atomic64_buffer.bc` and print the reader reports and byte lengths.

use dxbc_accc::bitstream::Bitstream;
use dxbc_accc::dxil_bitcode::inspect_bitcode_report;

fn main() {
    let fixture = include_bytes!("../tests/fixtures/dxc_atomic64_buffer.bc");
    let baseline = inspect_bitcode_report(fixture).expect("baseline report");
    println!("[baseline] bytes={} report={baseline:?}", fixture.len());

    let mut stream = Bitstream::parse(fixture).expect("parse baseline");
    stream
        .declare_function("dx.op.barrier", 1, 0)
        .expect("first declaration");
    println!("[1st] bytes={}", stream.as_bytes().len());

    stream
        .declare_function("dx.op.barrier", 1, 0)
        .expect("second declaration");
    let after_second = stream.clone().into_bytes();
    println!("[2nd] bytes={}", after_second.len());
    let report = inspect_bitcode_report(&after_second).expect("report after 2nd");
    println!("[2nd] report={report:?}");
    std::fs::write("/tmp/declared-two.bc", &after_second).expect("write 2nd");

    stream
        .declare_function("dx.op.atomicCompareExchange.i32", 4, 0)
        .expect("third declaration");
    let bytes = stream.into_bytes();
    println!("[3rd] bytes={}", bytes.len());
    let report = inspect_bitcode_report(&bytes).expect("report after 3rd");
    println!("[3rd] report={report:?}");
    std::fs::write("/tmp/declared-three.bc", &bytes).expect("write 3rd");

    let reparsed = Bitstream::parse(&bytes).expect("reparse");
    reparsed.assert_span_coverage().expect("coverage");
    assert_eq!(reparsed.into_bytes(), bytes, "round-trip");
    println!("[3rd] round-trip byte-identical, span coverage holds");
}
