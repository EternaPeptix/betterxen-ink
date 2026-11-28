# M3-F1: conformance coverage for the DXIL lowerings.
# A lowering which does nothing cannot pass this fixture.
# This is a native ARM64 Rust test binary, not a PE32+ guest.
add_test(NAME test_dxil_normalize
         COMMAND cargo test -p test-dxil-normalize
         WORKING_DIRECTORY ${CMAKE_SOURCE_DIR})
