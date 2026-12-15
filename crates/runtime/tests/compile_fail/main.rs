//! The pillars as compile errors: each case under `cases/` is code outside the kernel breaching one, and must not compile.

#[test]
fn a_pillar_breach_outside_the_kernel_does_not_compile() {
    trybuild::TestCases::new().compile_fail(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/compile_fail/cases/*.rs"));
}
