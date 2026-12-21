// P-086 E0: the palette workloads the walker work is measured against.

use orbital_core_base::alloc_meter;
use orbital_core_base::json_value::from_json_value;
use orbital_core_eval::evaluator::context::{BindingContext, BindingContextBuilder};
use orbital_core_eval::evaluator::Evaluator;
use serde_json::{json, Value as Json};

// E0 pin 10; 11 at E3 wave 3 (`array/pmap` boxed a packed range before mapping); 10 again at wave 4, pmap reads its input's view.
const ASSIGN_PIN: usize = 10;
// E0 pin 788; 789 at E3 wave 3, the same pmap copy; 788 at wave 4.
const LAB_PIN: usize = 788;

fn series(n: usize, mul: usize, modulus: usize, div: f64) -> Vec<f64> {
    (0..n).map(|i| ((i * mul) % modulus) as f64 / div).collect()
}

fn local(builder: BindingContextBuilder, name: &str, json: Json) -> BindingContextBuilder {
    builder.local(name, from_json_value(&json).unwrap())
}

fn assign_inputs(np: usize, m: usize) -> [Vec<f64>; 6] {
    [series(np, 37, 101, 3.0), series(np, 53, 97, 3.0), series(np, 71, 89, 3.0), series(m, 13, 29, 2.0), series(m, 17, 31, 2.0), series(m, 19, 37, 2.0)]
}

fn palette_assign(np: usize, m: usize) -> (Json, BindingContext) {
    let [pl, pa, pb, cl, ca, cc] = assign_inputs(np, m);
    let ctx = BindingContextBuilder::new();
    let ctx = local(ctx, "pl", json!(pl));
    let ctx = local(ctx, "pa", json!(pa));
    let ctx = local(ctx, "pb", json!(pb));
    let ctx = local(ctx, "cl", json!(cl));
    let ctx = local(ctx, "ca", json!(ca));
    let ctx = local(ctx, "cc", json!(cc));
    let ctx = local(ctx, "np", json!(np));
    let ctx = local(ctx, "m", json!(m)).build();
    let diff = |a: &str, b: &str, v: &str| json!([v, ["-", ["default", ["array/nth", a, "@p"], 0], ["default", ["array/nth", b, "@c"], 0]]]);
    let (dl, da, db) = (diff("@pl", "@cl", "dl"), diff("@pa", "@ca", "da"), diff("@pb", "@cc", "db"));
    let square = |v: &str| json!(["*", v, v]);
    let dist = json!(["let", [dl, da, db], ["+", square("@dl"), square("@da"), square("@db")]]);
    let inner = json!(["default", ["array/min", ["array/map", ["array/range", 0, "@m"], ["fn", "c", dist]]], 0]);
    (json!(["array/pmap", ["array/range", 0, "@np"], ["fn", "p", inner]]), ctx)
}

fn assign_expected(np: usize, m: usize) -> Vec<f64> {
    let [pl, pa, pb, cl, ca, cc] = assign_inputs(np, m);
    (0..np)
        .map(|p| {
            (0..m)
                .map(|c| {
                    let (dl, da, db) = (pl[p] - cl[c], pa[p] - ca[c], pb[p] - cc[c]);
                    dl * dl + da * da + db * db
                })
                .fold(f64::INFINITY, f64::min)
        })
        .collect()
}

fn channel(n: usize, mul: usize) -> Vec<i64> {
    (0..n).map(|i| ((i * mul) % 256) as i64).collect()
}

fn lab_pixels(n: usize) -> (Json, BindingContext) {
    let ctx = BindingContextBuilder::new();
    let ctx = local(ctx, "cr", json!(channel(n, 7)));
    let ctx = local(ctx, "cg", json!(channel(n, 11)));
    let ctx = local(ctx, "cb", json!(channel(n, 13)));
    let ctx = local(ctx, "pts", json!((0..n).collect::<Vec<_>>())).build();
    let lin_fn = json!(["fn", "c", ["let", [["s", ["default", ["/", "@c", 255], 0]]],
        ["if", ["<=", "@s", 0.04045], ["default", ["/", "@s", 12.92], 0], ["math/pow", ["default", ["/", ["+", "@s", 0.055], 1.055], 0], 2.4]]]]);
    let lin = json!(["array/map", ["array/range", 0, 256], lin_fn]);
    let chan = |name: &str, var: &str| json!([var, ["default", ["array/nth", "@lin", ["default", ["array/nth", name, "@i"], 0]], 0]]);
    let (r, g, b) = (chan("@cr", "R"), chan("@cg", "G"), chan("@cb", "B"));
    let y = json!(["y", ["+", ["*", "@R", 0.2126], ["*", "@G", 0.7152], ["*", "@B", 0.0722]]]);
    let l = json!(["-", ["*", 116, ["if", [">", "@y", 0.008856], ["math/pow", "@y", 0.3333333333333333], ["+", ["*", 7.787, "@y"], ["default", ["/", 16, 116], 0]]]], 16]);
    let body = json!(["let", [r, g, b], ["let", [y], l]]);
    (json!(["let", [["lin", lin]], ["array/pmap", "@pts", ["fn", "i", body]]]), ctx)
}

fn lab_expected(n: usize) -> Vec<f64> {
    let lin: Vec<f64> = (0..256)
        .map(|c| {
            let s = c as f64 / 255.0;
            if s <= 0.04045 { s / 12.92 } else { ((s + 0.055) / 1.055).powf(2.4) }
        })
        .collect();
    let (cr, cg, cb) = (channel(n, 7), channel(n, 11), channel(n, 13));
    (0..n)
        .map(|i| {
            let (r, g, b) = (lin[cr[i] as usize], lin[cg[i] as usize], lin[cb[i] as usize]);
            let y = r * 0.2126 + g * 0.7152 + b * 0.0722;
            116.0 * if y > 0.008856 { y.powf(0.3333333333333333) } else { 7.787 * y + 16.0 / 116.0 } - 16.0
        })
        .collect()
}

fn run(expr: &Json, ctx: &BindingContext) -> Vec<f64> {
    let sexpr = from_json_value(expr).unwrap();
    let value = Evaluator::new().evaluate(&sexpr, ctx).unwrap();
    let json = serde_json::to_value(value).unwrap();
    json.as_array().unwrap().iter().map(|n| n.as_f64().unwrap()).collect()
}

fn metered(expr: &Json, ctx: &BindingContext) -> usize {
    let sexpr = from_json_value(expr).unwrap();
    let evaluator = Evaluator::new();
    evaluator.evaluate(&sexpr, ctx).unwrap();
    alloc_meter::set_metering(true);
    let before = alloc_meter::thread_counts();
    evaluator.evaluate(&sexpr, ctx).unwrap();
    alloc_meter::thread_counts().since(before).allocs
}

fn assert_close(got: &[f64], want: &[f64]) {
    assert_eq!(got.len(), want.len());
    for (i, (g, w)) in got.iter().zip(want).enumerate() {
        assert!((g - w).abs() <= 1e-9, "element {i}: got {g}, want {w}");
    }
}

#[test]
fn palette_assign_matches_plain_rust() {
    let (expr, ctx) = palette_assign(20, 4);
    assert_close(&run(&expr, &ctx), &assign_expected(20, 4));
}

#[test]
fn palette_assign_allocation_pin() {
    let (expr, ctx) = palette_assign(100, 4);
    let allocs = metered(&expr, &ctx);
    eprintln!("palette_assign np=100 m=4 allocs={allocs}");
    assert!(allocs <= ASSIGN_PIN, "palette_assign allocated {allocs} times");
}

#[test]
#[ignore = "tool: times palette_assign"]
fn e0_bench_palette_assign_time() {
    let (expr, ctx) = palette_assign(20000, 8);
    let start = std::time::Instant::now();
    let got = run(&expr, &ctx);
    eprintln!("palette_assign np=20000 m=8: {} ms checksum={}", start.elapsed().as_millis(), got.iter().sum::<f64>());
}

#[test]
fn lab_pixels_matches_plain_rust() {
    let (expr, ctx) = lab_pixels(50);
    assert_close(&run(&expr, &ctx), &lab_expected(50));
}

#[test]
fn lab_pixels_allocation_pin() {
    let (expr, ctx) = lab_pixels(100);
    let allocs = metered(&expr, &ctx);
    eprintln!("lab_pixels n=100 allocs={allocs}");
    assert!(allocs <= LAB_PIN, "lab_pixels allocated {allocs} times");
}

/// Never answers: an island present on the thread that matches nothing in the loop.
struct Absent;

impl orbital_core_eval::evaluator::islands::IslandRunner for Absent {
    fn run(&self, _key: &str, _input: &[u8], _steps_left: u64, _meter: Option<&std::sync::Arc<orbital_core_eval::evaluator::steps::StepMeter>>) -> Option<(Vec<u8>, u64)> {
        None
    }
}

#[test]
fn an_island_matching_nothing_adds_no_allocation_to_a_warm_loop() {
    use orbital_core_base::ir::step::island::{IslandSpec, Machine};
    let (expr, ctx) = lab_pixels(100);
    let walked = metered(&expr, &ctx);
    let unrelated: orbital_core_base::schema::SExpression = from_json_value(&serde_json::json!(["math/hypot", 3, 4])).unwrap();
    let spec = IslandSpec {
        table: orbital_core_base::language::registry::operator_table_identity().unwrap_or_default().to_string(),
        key: orbital_core_base::schema::expression_fingerprint(&unrelated).unwrap(),
        head: "+".to_string(),
        arity: 3,
        inputs: Vec::new(),
        output: Machine::Float,
        wasm: Vec::new(),
        calls: Vec::new(),
    };
    orbital_core_eval::evaluator::islands::install(&[spec], Box::new(Absent)).unwrap();
    let consulted = metered(&expr, &ctx);
    orbital_core_eval::evaluator::islands::uninstall();
    assert_eq!(consulted, walked, "a consult that finds no island allocated");
}

#[test]
#[ignore = "tool: times lab_pixels"]
fn e0_bench_lab_pixels_time() {
    let (expr, ctx) = lab_pixels(20000);
    let start = std::time::Instant::now();
    let got = run(&expr, &ctx);
    eprintln!("lab_pixels n=20000: {} ms checksum={}", start.elapsed().as_millis(), got.iter().sum::<f64>());
}
