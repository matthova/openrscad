//! Oracle harness for OpenRSCAD.
//!
//! `cargo run -p xtask -- bless-echo`  — regenerate echo goldens from the
//!                                       installed OpenSCAD binary.
//! `cargo run -p xtask -- echo`        — run openrscad against the committed echo
//!                                       goldens and report a pass rate.
//!
//! The echo oracle is the executable spec for the interpreter (language dark
//! corners). Goldens are captured with
//! `openscad --export-format=echo -o - <file>` (no geometry render).

use openrscad_geom::Mesh;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

fn main() {
    let mode = std::env::args().nth(1).unwrap_or_else(|| "echo".into());
    let root = workspace_root();
    let cases = root.join("corpus/echo");
    let goldens = root.join("corpus/golden/echo");

    match mode.as_str() {
        "bless-echo" => bless_echo(&cases, &goldens),
        "echo" => {
            let ok = check_echo(&cases, &goldens);
            if !ok {
                std::process::exit(1);
            }
        }
        "bless-geom" => bless_geom(&root.join("corpus/geom"), &root.join("corpus/golden/geom")),
        "geom" => {
            if !check_geom(&root.join("corpus/geom"), &root.join("corpus/golden/geom")) {
                std::process::exit(1);
            }
        }
        "bless-bosl2" => bless_bosl2(&root),
        "bosl2" => {
            if !run_bosl2(&root) {
                std::process::exit(1);
            }
        }
        "bench" => run_bench(&root),
        "kernels" => {
            if !run_kernels(&root) {
                std::process::exit(1);
            }
        }
        "warm-gate" => {
            if !run_warm_gate(&root) {
                std::process::exit(1);
            }
        }
        other => {
            eprintln!("unknown command: {other}");
            eprintln!(
                "usage: xtask [bless-echo|echo|bless-geom|geom|bless-bosl2|bosl2|bench|kernels|warm-gate]"
            );
            std::process::exit(2);
        }
    }
}

/// The BOSL2 function-oriented test files (BSD-licensed submodule). Each holds
/// many `[[test]]` blocks; the gate runs **all** of them (M2 originally ran only
/// the first per file). `test_quaternions` is intentionally absent — it does not
/// exist in the pinned submodule.
const BOSL2_SUBSET: [&str; 15] = [
    "test_math",
    "test_lists",
    "test_comparisons",
    "test_strings",
    "test_vectors",
    "test_linalg",
    "test_trigonometry",
    "test_utility",
    "test_fnliterals",
    "test_structs",
    "test_coords",
    "test_affine",
    "test_geometry",
    "test_paths",
    "test_regions",
];

/// Total `[[test]]` blocks in [`BOSL2_SUBSET`] at the pinned BOSL2 submodule
/// revision. This is independent of the number that pass: adding, removing, or
/// silently failing to extract a block must make the gate red.
const BOSL2_EXPECTED_BLOCKS: usize = 513;

/// Stable identity for one block in the pinned suite. Names alone are not unique
/// (`test_utility.scadtest` contains two `test_segs` blocks), so baselines and
/// diagnostics also carry the source file and 1-based block ordinal.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct Bosl2BlockId {
    file: String,
    ordinal: usize,
    name: String,
}

impl std::fmt::Display for Bosl2BlockId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}#{:03} `{}`", self.file, self.ordinal, self.name)
    }
}

/// One extracted `[[test]]` block: its name, script, and whether it is expected
/// to evaluate successfully. `expect_success = false` blocks assert that bad
/// input is *rejected* — they pass when evaluation errors, not when it succeeds.
struct Bosl2Block {
    id: Bosl2BlockId,
    script: String,
    expect_success: bool,
}

/// Extract every `[[test]]` block from a `.scadtest` file.
fn extract_tests(file: &str, raw: &str) -> Vec<Bosl2Block> {
    let mut out = Vec::new();
    for (index, chunk) in raw.split("[[test]]").skip(1).enumerate() {
        let name = chunk.find("name = \"").and_then(|i| {
            let rest = &chunk[i + "name = \"".len()..];
            rest.find('"').map(|j| rest[..j].to_string())
        });
        let script = chunk.find("script = '''").and_then(|i| {
            let rest = &chunk[i + "script = '''".len()..];
            rest.find("'''").map(|j| rest[..j].to_string())
        });
        // `expect_success = false` (before the script body) inverts the pass
        // condition; absence means the default `true`.
        let expect_success = !chunk
            .split_once("script = '''")
            .map(|(head, _)| head)
            .unwrap_or(chunk)
            .contains("expect_success = false");
        if let (Some(name), Some(script)) = (name, script) {
            out.push(Bosl2Block {
                id: Bosl2BlockId {
                    file: file.to_string(),
                    ordinal: index + 1,
                    name,
                },
                script,
                expect_success,
            });
        }
    }
    out
}

/// Whether a single BOSL2 block passes. A normal block must parse, evaluate
/// without error, and run at least one assert (0 asserts is a vacuous pass). An
/// `expect_success = false` block instead must parse but *fail* to evaluate —
/// it exists to prove bad input is rejected.
fn bosl2_block_passes(b: &Bosl2Block, dir_str: &str) -> bool {
    match openrscad_syntax::parse(&b.script) {
        Ok(prog) => {
            // Function/assert blocks only; no render happens, so `$preview` is
            // true as it would be under `--export-format=echo`.
            let result = openrscad_eval::eval_program_with_mode(
                &prog,
                &DiskResolver::default(),
                dir_str,
                &[],
                openrscad_eval::RenderMode::Preview,
            );
            if b.expect_success {
                matches!(result, Ok(out) if out.asserts_run > 0)
            } else {
                result.is_err()
            }
        }
        Err(_) => false,
    }
}

struct Bosl2BlockResult {
    id: Bosl2BlockId,
    passed: bool,
}

/// Run every `[[test]]` block of one file through openrscad, preserving source
/// order and one result per block (including duplicate names). `Err` means the
/// file is missing, unreadable, or contains no extractable blocks.
fn bosl2_file_results(dir: &Path, name: &str) -> Result<Vec<Bosl2BlockResult>, String> {
    let raw =
        fs::read_to_string(dir.join(format!("{name}.scadtest"))).map_err(|e| e.to_string())?;
    let tests = extract_tests(name, &raw);
    if tests.is_empty() {
        return Err("no [[test]] blocks (corrupt or wrong format)".into());
    }
    let dir_str = dir.to_string_lossy().into_owned();
    Ok(tests
        .into_iter()
        .map(|block| Bosl2BlockResult {
            passed: bosl2_block_passes(&block, &dir_str),
            id: block.id,
        })
        .collect())
}

/// One per-file passing-baseline line. The file component is carried by the
/// containing `test_*.txt`; each line stores `<ordinal>\t<name>`.
fn format_passing_id(id: &Bosl2BlockId) -> String {
    format!("{}\t{}", id.ordinal, id.name)
}

fn parse_passing_ids(file: &str, raw: &str) -> Result<BTreeSet<Bosl2BlockId>, String> {
    let mut ids = BTreeSet::new();
    for (line_no, line) in raw.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((ordinal, name)) = line.split_once(char::is_whitespace) else {
            return Err(format!("line {}: expected <ordinal> <name>", line_no + 1));
        };
        let ordinal = ordinal
            .parse::<usize>()
            .map_err(|_| format!("line {}: invalid ordinal {ordinal:?}", line_no + 1))?;
        let id = Bosl2BlockId {
            file: file.to_string(),
            ordinal,
            name: name.trim().to_string(),
        };
        if id.ordinal == 0 || id.name.is_empty() {
            return Err(format!("line {}: empty name or zero ordinal", line_no + 1));
        }
        if !ids.insert(id.clone()) {
            return Err(format!("line {}: duplicate identity {id}", line_no + 1));
        }
    }
    Ok(ids)
}

/// Global expected-failure manifest line: `<file>\t<ordinal>\t<name>`.
fn format_expected_failure(id: &Bosl2BlockId) -> String {
    format!("{}\t{}\t{}", id.file, id.ordinal, id.name)
}

fn parse_expected_failures(raw: &str) -> Result<BTreeSet<Bosl2BlockId>, String> {
    let mut ids = BTreeSet::new();
    for (line_no, line) in raw.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.splitn(3, char::is_whitespace);
        let (Some(file), Some(ordinal), Some(name)) = (fields.next(), fields.next(), fields.next())
        else {
            return Err(format!(
                "line {}: expected <file> <ordinal> <name>",
                line_no + 1
            ));
        };
        let ordinal = ordinal
            .parse::<usize>()
            .map_err(|_| format!("line {}: invalid ordinal {ordinal:?}", line_no + 1))?;
        let id = Bosl2BlockId {
            file: file.to_string(),
            ordinal,
            name: name.trim().to_string(),
        };
        if id.ordinal == 0 || id.name.is_empty() {
            return Err(format!("line {}: empty name or zero ordinal", line_no + 1));
        }
        if !ids.insert(id.clone()) {
            return Err(format!("line {}: duplicate identity {id}", line_no + 1));
        }
    }
    Ok(ids)
}

/// Regenerate the per-file passing identities and explicit expected-failure
/// manifest from openrscad's current behavior. Dev-only; needs the pinned
/// submodule checked out. Refuses to write a partial or wrong-sized suite.
fn bless_bosl2(root: &Path) {
    let dir = root.join("corpus/BOSL2/tests");
    let goldens = root.join("corpus/golden/bosl2");
    let mut reports = Vec::new();
    let mut total_blocks = 0;
    for name in BOSL2_SUBSET {
        match bosl2_file_results(&dir, name) {
            Ok(results) => {
                total_blocks += results.len();
                reports.push((name, results));
            }
            Err(e) => {
                eprintln!("  !  {name}: {e}");
                eprintln!("refusing to write incomplete BOSL2 baselines");
                return;
            }
        }
    }
    if total_blocks != BOSL2_EXPECTED_BLOCKS {
        eprintln!(
            "refusing to write BOSL2 baselines: found {total_blocks} blocks, expected {BOSL2_EXPECTED_BLOCKS}"
        );
        return;
    }

    fs::create_dir_all(&goldens).unwrap();
    let mut expected_failures = Vec::new();
    for (name, results) in &reports {
        let passing: Vec<String> = results
            .iter()
            .filter(|r| r.passed)
            .map(|r| format_passing_id(&r.id))
            .collect();
        expected_failures.extend(results.iter().filter(|r| !r.passed).map(|r| r.id.clone()));
        fs::write(
            goldens.join(format!("{name}.txt")),
            format!("{}\n", passing.join("\n")),
        )
        .unwrap();
        eprintln!("  {name}: {}/{} blessed", passing.len(), results.len());
    }
    let mut failure_manifest =
        String::from("# Expected BOSL2 failures: <file> <1-based [[test]] ordinal> <name>\n");
    for id in &expected_failures {
        failure_manifest.push_str(&format_expected_failure(id));
        failure_manifest.push('\n');
    }
    fs::write(goldens.join("expected-failures.tsv"), failure_manifest).unwrap();
    eprintln!("blessed BOSL2 baselines into {}", goldens.display());
}

/// Run BOSL2's function suite through openrscad, block by block, gated against the
/// committed per-file passing identities and explicit expected-failure manifest.
/// Returns `true` only if all 513 file+ordinal+name identities and their outcomes
/// match exactly. A regression, unblessed improvement, renamed/reordered block,
/// duplicate-name outcome change, missing file, or malformed baseline is red.
fn run_bosl2(root: &Path) -> bool {
    let dir = root.join("corpus/BOSL2/tests");
    let goldens = root.join("corpus/golden/bosl2");
    let mut ok = true;
    let mut expected_pass = BTreeSet::new();
    let expected_fail = match fs::read_to_string(goldens.join("expected-failures.tsv")) {
        Ok(raw) => match parse_expected_failures(&raw) {
            Ok(ids) => ids,
            Err(e) => {
                println!("  ?  malformed expected-failures.tsv: {e}");
                ok = false;
                BTreeSet::new()
            }
        },
        Err(e) => {
            println!("  ?  no expected-failures.tsv ({e}; run `xtask bless-bosl2`)");
            ok = false;
            BTreeSet::new()
        }
    };
    let mut current_all = BTreeSet::new();
    let mut current_pass = BTreeSet::new();
    let mut reports = Vec::new();

    for name in BOSL2_SUBSET {
        let results = match bosl2_file_results(&dir, name) {
            Ok(results) => results,
            Err(e) => {
                println!("  MISSING {name} ({e})");
                ok = false;
                continue;
            }
        };
        for result in &results {
            current_all.insert(result.id.clone());
            if result.passed {
                current_pass.insert(result.id.clone());
            }
        }
        reports.push((name, results));

        match fs::read_to_string(goldens.join(format!("{name}.txt"))) {
            Ok(raw) => match parse_passing_ids(name, &raw) {
                Ok(ids) => expected_pass.extend(ids),
                Err(e) => {
                    println!("  ?  {name}: malformed passing baseline: {e}");
                    ok = false;
                }
            },
            Err(_) => {
                println!("  ?  {name}: no passing baseline (run `xtask bless-bosl2`)");
                ok = false;
            }
        }
    }

    let overlap: Vec<_> = expected_pass.intersection(&expected_fail).collect();
    if !overlap.is_empty() {
        ok = false;
        println!("  ?  baseline marks blocks as both passing and expected-failing:");
        for id in overlap {
            println!("     - {id}");
        }
    }
    let expected_all: BTreeSet<_> = expected_pass.union(&expected_fail).cloned().collect();
    if expected_all.len() != BOSL2_EXPECTED_BLOCKS {
        ok = false;
        println!(
            "  ?  baseline identities: {}, expected {}",
            expected_all.len(),
            BOSL2_EXPECTED_BLOCKS
        );
    }
    if current_all.len() != BOSL2_EXPECTED_BLOCKS {
        ok = false;
        println!(
            "  ?  extracted blocks: {}, expected {}",
            current_all.len(),
            BOSL2_EXPECTED_BLOCKS
        );
    }

    let current_fail: BTreeSet<_> = current_all.difference(&current_pass).cloned().collect();
    for (name, results) in &reports {
        let passed = results.iter().filter(|r| r.passed).count();
        let file_ok = results.iter().all(|r| {
            (r.passed && expected_pass.contains(&r.id))
                || (!r.passed && expected_fail.contains(&r.id))
        });
        println!(
            "  {} {name}: {passed}/{}",
            if file_ok { "PASS" } else { "FAIL" },
            results.len()
        );
        for result in results.iter().filter(|r| !r.passed) {
            let label = if expected_fail.contains(&result.id) {
                "XFAIL"
            } else {
                "UNEXPECTED-FAIL"
            };
            println!("     {label}: {}", result.id);
        }
    }

    let missing_ids: Vec<_> = expected_all.difference(&current_all).collect();
    let new_ids: Vec<_> = current_all.difference(&expected_all).collect();
    let regressions: Vec<_> = expected_pass.difference(&current_pass).collect();
    let improvements: Vec<_> = current_pass.difference(&expected_pass).collect();
    let wrong_failures: Vec<_> = current_fail.difference(&expected_fail).collect();

    if !missing_ids.is_empty() {
        ok = false;
        println!("\n  Baseline identities missing from the pinned suite:");
        for id in missing_ids {
            println!("     - {id}");
        }
    }
    if !new_ids.is_empty() {
        ok = false;
        println!("\n  Unbaselined identities found in the pinned suite:");
        for id in new_ids {
            println!("     + {id}");
        }
    }
    if !regressions.is_empty() {
        ok = false;
        println!("\n  Regressions (expected pass, now failing or missing):");
        for id in regressions {
            println!("     - {id}");
        }
    }
    if !improvements.is_empty() {
        ok = false;
        println!("\n  Improvements (expected failure/new block now passing):");
        for id in improvements {
            println!("     + {id} — run `xtask bless-bosl2`");
        }
    }
    if !wrong_failures.is_empty() {
        ok = false;
        println!("\n  Unexpected failures:");
        for id in wrong_failures {
            println!("     - {id}");
        }
    }

    let total_blocks = current_all.len();
    let total_pass = current_pass.len();
    let expected_failure_count = current_fail.intersection(&expected_fail).count();
    println!(
        "\nBOSL2 expected failures: {expected_failure_count}/{}",
        expected_fail.len()
    );
    let pct = if total_blocks == 0 {
        0.0
    } else {
        total_pass as f64 / total_blocks as f64 * 100.0
    };
    println!("BOSL2 test blocks: {total_pass}/{total_blocks} ({pct:.0}%)");
    if total_blocks == 0 {
        eprintln!("error: no BOSL2 blocks executed — is the corpus/BOSL2 submodule checked out?");
        ok = false;
    }
    ok
}

/// Dual-baseline benchmark (M3 exit): time the release `openrscad` binary against
/// OpenSCAD's two backends (CGAL default + Manifold) on a set of pinned models,
/// full process wall-clock, best of N runs. Requires `cargo build --release`
/// first and `openscad` on PATH.
fn run_bench(root: &Path) {
    const RUNS: usize = 3;
    let openrscad = root.join("target/release/openrscad");
    if !openrscad.exists() {
        eprintln!(
            "release binary not found at {} — run `cargo build --release` first",
            openrscad.display()
        );
        std::process::exit(2);
    }
    let out = std::env::temp_dir().join("openrscad_bench.stl");
    let models: [(&str, &str); 6] = [
        ("lamp-shade", "examples/lamp.scad"),
        ("booleans", "benches/models/booleans.scad"),
        ("rounded", "benches/models/rounded.scad"),
        ("mink-union", "benches/models/minkowski_union.scad"),
        ("gears", "benches/models/gears.scad"),
        ("eval-bound", "benches/models/evalbound.scad"),
    ];

    println!("Dual-baseline benchmark — best of {RUNS} runs, full-process wall-clock (ms).\n");
    println!(
        "{:<12} {:>10} {:>12} {:>8} {:>12} {:>8}",
        "model", "openrscad", "oscad-CGAL", "×", "oscad-Mfld", "×"
    );
    println!("{}", "-".repeat(66));

    for (name, rel) in models {
        let path = root.join(rel);
        let q = bench_cmd(
            openrscad.to_str().unwrap(),
            &[path.to_str().unwrap(), "-o", out.to_str().unwrap()],
            RUNS,
        );
        let cgal = bench_cmd(
            "openscad",
            &["-o", out.to_str().unwrap(), path.to_str().unwrap()],
            RUNS,
        );
        let mfld = bench_cmd(
            "openscad",
            &[
                "--backend=manifold",
                "-o",
                out.to_str().unwrap(),
                path.to_str().unwrap(),
            ],
            RUNS,
        );
        let fmt = |t: Option<f64>| {
            t.map(|v| format!("{v:.0}"))
                .unwrap_or_else(|| "FAIL".into())
        };
        let speed = |base: Option<f64>| match (base, q) {
            (Some(b), Some(qq)) if qq > 0.0 => format!("{:.1}", b / qq),
            _ => "-".into(),
        };
        println!(
            "{:<12} {:>10} {:>12} {:>8} {:>12} {:>8}",
            name,
            fmt(q),
            fmt(cgal),
            speed(cgal),
            fmt(mfld),
            speed(mfld),
        );
    }
    println!("\n(× = OpenSCAD time / openrscad time; higher is openrscad being faster.)");

    warm_edit_bench(root, &models);
}

/// Warm-edit performance gate (the M4 promise) — CI-safe: no OpenSCAD binary
/// and no prebuilt release `openrscad` needed, unlike `bench`. Renders each
/// `benches/models/*.scad` cold (fresh cache) then warm (same cache, a fresh
/// but structurally identical re-eval → all cache hits) in-process with the
/// native kernel, and asserts the warm re-render stays under a generous
/// threshold.
///
/// This is the guard for `GeomCache`'s structural-hash / invalidation logic,
/// which fails silently: if caching regresses, the warm render recomputes
/// geometry so warm ≈ cold, and a heavy model blows the threshold. An empty or
/// unreadable model corpus is a hard failure — a broken glob must not report a
/// vacuous pass in CI (same principle as the bosl2/geom oracles).
fn run_warm_gate(root: &Path) -> bool {
    // Generous vs the <100 ms M4 target: shared CI runners are noisy even
    // best-of-N, but a blown cache (warm ≈ cold on the heavy models) lands far
    // above this, so the headroom doesn't cost sensitivity.
    const WARM_GATE_MS: f64 = 20.0;
    const WARM_RUNS: usize = 5;

    let dir = root.join("benches/models");
    let mut models: Vec<PathBuf> = match fs::read_dir(&dir) {
        Ok(rd) => rd
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("scad"))
            .collect(),
        Err(e) => {
            eprintln!("warm-gate: cannot read {}: {e}", dir.display());
            return false;
        }
    };
    models.sort();
    if models.is_empty() {
        eprintln!(
            "warm-gate: no .scad models in {} — refusing to pass vacuously",
            dir.display()
        );
        return false;
    }

    println!(
        "Warm-edit gate — in-process, native kernel, best of {WARM_RUNS} runs (ms). \
         Threshold: warm < {WARM_GATE_MS:.0} ms\n"
    );
    println!("{:<14} {:>10} {:>10} {:>8}", "model", "cold", "warm", "");
    println!("{}", "-".repeat(44));

    let kernel = openrscad_geom::DefaultKernel::new();
    let mut all_ok = true;
    for path in &models {
        let name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("?");
        let base_dir = path
            .parent()
            .map(|d| d.to_string_lossy().into_owned())
            .unwrap_or_default();

        let src = match fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("warm-gate: {name}: read failed: {e}");
                all_ok = false;
                continue;
            }
        };
        let prog = match openrscad_syntax::parse(&src) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("warm-gate: {name}: parse failed: {e}");
                all_ok = false;
                continue;
            }
        };
        let eval = || openrscad_eval::eval_program_with(&prog, &DiskResolver::default(), &base_dir);
        let out = match eval() {
            Ok(o) => o,
            Err(e) => {
                eprintln!("warm-gate: {name}: eval failed: {}", e.message);
                all_ok = false;
                continue;
            }
        };

        let mut cache = openrscad_geom::GeomCache::new();
        let t0 = Instant::now();
        let _ = openrscad_geom::render_cached(&out.node, &kernel, &mut cache);
        let cold = t0.elapsed().as_secs_f64() * 1000.0;

        // Best-of-N warm: re-eval a fresh (structurally identical) tree each
        // iteration so the timing includes the cache lookup rather than reusing
        // a Mesh handle we happened to keep alive.
        let mut warm = f64::INFINITY;
        let mut render_failed = false;
        for _ in 0..WARM_RUNS {
            let out2 = match eval() {
                Ok(o) => o,
                Err(e) => {
                    eprintln!("warm-gate: {name}: re-eval failed: {}", e.message);
                    render_failed = true;
                    break;
                }
            };
            let t1 = Instant::now();
            let _ = openrscad_geom::render_cached(&out2.node, &kernel, &mut cache);
            warm = warm.min(t1.elapsed().as_secs_f64() * 1000.0);
        }
        if render_failed {
            all_ok = false;
            continue;
        }

        let ok = warm < WARM_GATE_MS;
        all_ok &= ok;
        println!(
            "{:<14} {:>10.1} {:>10.2} {:>8}",
            name,
            cold,
            warm,
            if ok { "ok" } else { "FAIL" }
        );
    }

    if all_ok {
        println!("\nwarm-gate: PASS — every model warm-re-renders under {WARM_GATE_MS:.0} ms.");
    } else {
        eprintln!(
            "\nwarm-gate: FAIL — a model regressed (warm ≥ {WARM_GATE_MS:.0} ms) or failed to \
             render. A warm time near its cold time means the GeomCache stopped hitting."
        );
    }
    all_ok
}

/// Warm-edit bench (M4 exit): in-process, native kernel, render each model with
/// a fresh cache (cold) then re-render the same tree reusing the cache (warm).
/// The warm number is the floor for an edit that doesn't change geometry — and
/// a real geometry edit re-renders only the changed root-to-leaf path.
fn warm_edit_bench(root: &Path, models: &[(&str, &str)]) {
    println!("\nWarm re-render — in-process, native kernel, cache reused (ms):\n");
    println!(
        "{:<12} {:>10} {:>10} {:>10}",
        "model", "cold", "warm", "speed-up"
    );
    println!("{}", "-".repeat(46));
    let kernel = openrscad_geom::DefaultKernel::new();
    for (name, rel) in models {
        let path = root.join(rel);
        let Ok(src) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(prog) = openrscad_syntax::parse(&src) else {
            continue;
        };
        let dir = path
            .parent()
            .map(|d| d.to_string_lossy().into_owned())
            .unwrap_or_default();
        let eval =
            |()| openrscad_eval::eval_program_with(&prog, &DiskResolver::default(), &dir).ok();
        let Some(out) = eval(()) else { continue };
        let mut cache = openrscad_geom::GeomCache::new();
        let t0 = Instant::now();
        let _ = openrscad_geom::render_cached(&out.node, &kernel, &mut cache);
        let cold = t0.elapsed().as_secs_f64() * 1000.0;
        // A fresh eval yields a structurally identical tree → all cache hits.
        let Some(out2) = eval(()) else { continue };
        let t1 = Instant::now();
        let _ = openrscad_geom::render_cached(&out2.node, &kernel, &mut cache);
        let warm = t1.elapsed().as_secs_f64() * 1000.0;
        let speedup = if warm > 0.0 {
            format!("{:.0}×", cold / warm)
        } else {
            "-".into()
        };
        println!("{:<12} {:>10.1} {:>10.2} {:>10}", name, cold, warm, speedup);
    }
    println!("\n(warm = unchanged tree, all cache hits — the incremental-edit floor.)");
}

/// Every geometry kernel compiled into this build, labelled for reports.
fn available_kernels() -> Vec<(&'static str, Box<dyn openrscad_geom::Kernel>)> {
    let mut v: Vec<(&'static str, Box<dyn openrscad_geom::Kernel>)> = Vec::new();
    #[cfg(feature = "cpp-kernel")]
    v.push((
        "manifold (C++)",
        Box::new(openrscad_geom::ManifoldKernel::new()),
    ));
    v.push((
        if cfg!(feature = "parallel") {
            "manifold-rust (parallel)"
        } else {
            "manifold-rust"
        },
        Box::new(openrscad_geom::RustManifoldKernel::new()),
    ));
    v
}

/// Kernel differential + benchmark: render every `benches/models` and
/// `corpus/geom` case cold (fresh cache, best of 3) with each kernel compiled
/// into this build, and compare success, manifoldness, component count, volume
/// and bounding box against the first kernel (C++ Manifold in a default build).
///
/// Fails only when kernels disagree on success/manifoldness/components or
/// volume/bbox beyond the geom oracle's tolerances; timings are informational.
/// Run in release for meaningful numbers, e.g.
/// `cargo run --release -p xtask -- kernels` and again with
/// `--features parallel` to measure the pure-Rust kernel's Rayon mode.
fn run_kernels(root: &Path) -> bool {
    const RUNS: usize = 3;
    let kernels = available_kernels();
    let mut cases: Vec<PathBuf> = scad_cases(&root.join("benches/models"));
    cases.extend(scad_cases(&root.join("corpus/geom")));
    if cases.is_empty() {
        eprintln!("kernels: no cases found — refusing to pass vacuously");
        return false;
    }

    let names: Vec<&str> = kernels.iter().map(|(n, _)| *n).collect();
    println!(
        "Kernel comparison — cold render, best of {RUNS} runs (ms). Kernels: {}\n",
        names.join(", ")
    );
    let mut header = format!("{:<34}", "case");
    for n in &names {
        header.push_str(&format!(" {n:>24}"));
    }
    if kernels.len() > 1 {
        header.push_str(&format!(" {:>8}  diff", "×"));
    }
    println!("{header}");
    println!("{}", "-".repeat(header.chars().count() + 8));

    let mut totals = vec![0.0f64; kernels.len()];
    let mut divergent = 0usize;
    for case in &cases {
        let rel = case.strip_prefix(root).unwrap_or(case).to_string_lossy();
        let label: String = rel
            .trim_start_matches("corpus/")
            .trim_start_matches("benches/")
            .trim_end_matches(".scad")
            .chars()
            .take(34)
            .collect();
        let dir = case
            .parent()
            .map(|d| d.to_string_lossy().into_owned())
            .unwrap_or_else(|| ".".into());
        let Ok(src) = fs::read_to_string(case) else {
            continue;
        };
        let Ok(prog) = openrscad_syntax::parse(&src) else {
            println!("{label:<34} (parse error, skipped)");
            continue;
        };
        let Ok(out) = openrscad_eval::eval_program_with(&prog, &DiskResolver::default(), &dir)
        else {
            println!("{label:<34} (eval error, skipped)");
            continue;
        };

        let mut results: Vec<(Option<f64>, Result<GeomMetrics, String>)> = Vec::new();
        for (_, kernel) in &kernels {
            let mut best: Option<f64> = None;
            let mut mesh = Err(String::new());
            for _ in 0..RUNS {
                let mut cache = openrscad_geom::GeomCache::new();
                let t0 = Instant::now();
                let r = openrscad_geom::render_cached(&out.node, kernel.as_ref(), &mut cache);
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                match r {
                    Ok(m) => {
                        best = Some(best.map_or(ms, |b| b.min(ms)));
                        mesh = Ok(m);
                    }
                    Err(e) => {
                        mesh = Err(e.to_string());
                        break;
                    }
                }
            }
            results.push((best, mesh.map(|m| metrics(&m))));
        }

        let mut line = format!("{label:<34}");
        for (i, (t, m)) in results.iter().enumerate() {
            let cell = match (t, m) {
                (Some(t), Ok(_)) => {
                    totals[i] += t;
                    format!("{t:.1}")
                }
                _ => "FAIL".into(),
            };
            line.push_str(&format!(" {cell:>24}"));
        }
        if kernels.len() > 1 {
            let speed = match (results[0].0, results[1].0) {
                (Some(a), Some(b)) if b > 0.0 => format!("{:.2}", a / b),
                _ => "-".into(),
            };
            let diffs = kernel_diffs(&results[0].1, &results[1].1);
            if !diffs.is_empty() {
                divergent += 1;
            }
            line.push_str(&format!(" {speed:>8}  {}", diffs.join("; ")));
        } else if let Err(e) = &results[0].1 {
            line.push_str(&format!("  {e}"));
        }
        println!("{line}");
    }

    let mut total_line = format!("{:<34}", "total");
    for t in &totals {
        total_line.push_str(&format!(" {:>24}", format!("{t:.0}")));
    }
    println!("{}\n{total_line}", "-".repeat(34 + 25 * totals.len()));
    if kernels.len() > 1 {
        println!(
            "\n(× = {} time / {} time; higher means the second kernel is faster.)",
            names[0], names[1]
        );
        println!("kernels: {divergent}/{} cases diverge", cases.len());
    }
    divergent == 0
}

/// Disagreements between two kernels' renders of the same tree, using the geom
/// oracle's tolerances. Triangle counts are not compared: triangulation is an
/// implementation detail of each kernel.
fn kernel_diffs(a: &Result<GeomMetrics, String>, b: &Result<GeomMetrics, String>) -> Vec<String> {
    let (a, b) = match (a, b) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(_), Err(_)) => return Vec::new(),
        (Ok(_), Err(e)) => return vec![format!("second failed: {e}")],
        (Err(e), Ok(_)) => return vec![format!("first failed: {e}")],
    };
    let mut d = Vec::new();
    if a.manifold != b.manifold {
        d.push(format!("manifold {} vs {}", a.manifold, b.manifold));
    }
    if a.components != b.components {
        d.push(format!("components {} vs {}", a.components, b.components));
    }
    let rel = (a.volume - b.volume).abs() / a.volume.abs().max(1e-9);
    if rel > VOL_REL && (a.volume - b.volume).abs() > VOL_ABS {
        d.push(format!("volume {:.4} vs {:.4}", a.volume, b.volume));
    }
    match (a.bbox, b.bbox) {
        (Some((amin, amax)), Some((bmin, bmax))) => {
            let off = (0..3)
                .map(|i| (amin[i] - bmin[i]).abs().max((amax[i] - bmax[i]).abs()))
                .fold(0.0, f64::max);
            if off > BBOX_ABS {
                d.push(format!("bbox off by {off:.4}"));
            }
        }
        (None, None) => {}
        _ => d.push("bbox presence differs".into()),
    }
    d
}

/// Best-of-`runs` full-process wall-clock in ms; `None` if the command fails.
fn bench_cmd(cmd: &str, args: &[&str], runs: usize) -> Option<f64> {
    let mut best: Option<f64> = None;
    for _ in 0..runs {
        let t0 = Instant::now();
        let status = Command::new(cmd).args(args).output();
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        match status {
            Ok(o) if o.status.success() => best = Some(best.map_or(ms, |b| b.min(ms))),
            _ => return best, // command missing or errored
        }
    }
    best
}

fn workspace_root() -> PathBuf {
    // xtask/ -> workspace root
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf()
}

fn scad_cases(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("reading {}: {e}", dir.display()))
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "scad"))
        .collect();
    v.sort();
    v
}

/// Capture only the `ECHO:` lines from some console output.
fn echo_lines(s: &str) -> Vec<String> {
    s.lines()
        .filter(|l| l.starts_with("ECHO:") || l.starts_with("WARNING:") || l.starts_with("ERROR:"))
        .filter(|l| l.starts_with("ECHO:"))
        .map(|l| l.to_string())
        .collect()
}

/// Resolves `include`/`use` next to the including file first, then in each
/// library directory — the same order the CLI applies to `OPENSCADPATH`.
#[derive(Default)]
struct DiskResolver {
    libs: Vec<String>,
}

impl DiskResolver {
    /// Candidate paths for `path` seen from `from_dir`, in resolution order.
    fn candidates(&self, path: &str, from_dir: &str) -> impl Iterator<Item = PathBuf> + '_ {
        std::iter::once(Path::new(from_dir).join(path)).chain(
            self.libs
                .iter()
                .map(move |lib| Path::new(lib).join(path))
                .collect::<Vec<_>>(),
        )
    }
}

impl openrscad_eval::FileResolver for DiskResolver {
    fn load(&self, path: &str, from_dir: &str) -> Option<openrscad_eval::LoadedFile> {
        let (p, source) = self
            .candidates(path, from_dir)
            .find_map(|p| fs::read_to_string(&p).ok().map(|s| (p, s)))?;
        let key = fs::canonicalize(&p)
            .map(|c| c.to_string_lossy().into_owned())
            .unwrap_or_else(|_| p.to_string_lossy().into_owned());
        let dir = p
            .parent()
            .map(|d| d.to_string_lossy().into_owned())
            .unwrap_or_default();
        Some(openrscad_eval::LoadedFile { key, source, dir })
    }

    /// Raw bytes for `import()` of meshes/2D files (STL/OFF/3MF/DXF/SVG).
    fn load_bytes(&self, path: &str, from_dir: &str) -> Option<Vec<u8>> {
        self.candidates(path, from_dir)
            .find_map(|p| fs::read(p).ok())
    }
}

/// Library directories declared by a case as `// oracle: libs <dir> [<dir>…]`,
/// resolved against the case's own directory. These stand in for the hosts'
/// `OPENSCADPATH`, which the oracle reads from the environment.
fn oracle_libs(case: &Path, src: &str) -> Vec<String> {
    let dir = case.parent().unwrap_or(Path::new("."));
    src.lines()
        .filter_map(|l| l.trim().strip_prefix("// oracle:"))
        .flat_map(|rest| {
            let toks: Vec<&str> = rest.split_whitespace().collect();
            match toks.split_first() {
                Some((&"libs", rest)) => rest.to_vec(),
                _ => Vec::new(),
            }
        })
        .map(|d| dir.join(d).to_string_lossy().into_owned())
        .collect()
}

fn openrscad_echo(case: &Path) -> Vec<String> {
    let src = match fs::read_to_string(case) {
        Ok(s) => s,
        Err(e) => return vec![format!("ERROR: read: {e}")],
    };
    let dir = case
        .parent()
        .map(|d| d.to_string_lossy().into_owned())
        .unwrap_or_else(|| ".".into());
    let resolver = DiskResolver {
        libs: oracle_libs(case, &src),
    };
    match openrscad_syntax::parse(&src) {
        // The oracle runs `--export-format=echo`, which performs no render, so
        // upstream reports `$preview == true`. Match that or the gate compares
        // two different modes.
        Ok(prog) => match openrscad_eval::eval_program_with_mode(
            &prog,
            &resolver,
            &dir,
            &[],
            openrscad_eval::RenderMode::Preview,
        ) {
            Ok(out) => out.echoes,
            Err(e) => vec![format!("ERROR: {}", e.message)],
        },
        Err(e) => vec![format!("ERROR: parse: {}", e.message)],
    }
}

fn bless_echo(cases: &Path, goldens: &Path) {
    fs::create_dir_all(goldens).unwrap();
    let mut n = 0;
    for case in scad_cases(cases) {
        let src = fs::read_to_string(&case).unwrap_or_default();
        let mut cmd = Command::new("openscad");
        cmd.args(["--export-format=echo", "-o", "-"]).arg(&case);
        let libs = oracle_libs(&case, &src);
        if !libs.is_empty() {
            cmd.env("OPENSCADPATH", libs.join(":"));
        }
        let out = cmd
            .output()
            .expect("failed to run openscad — is it installed and on PATH?");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let golden = echo_lines(&stdout).join("\n");
        let name = case.file_stem().unwrap().to_string_lossy();
        let dst = goldens.join(format!("{name}.txt"));
        fs::write(&dst, format!("{golden}\n")).unwrap();
        n += 1;
    }
    eprintln!("blessed {n} echo goldens into {}", goldens.display());
}

fn check_echo(cases: &Path, goldens: &Path) -> bool {
    let mut pass = 0;
    let mut total = 0;
    let mut failures = Vec::new();

    for case in scad_cases(cases) {
        let name = case.file_stem().unwrap().to_string_lossy().to_string();
        let golden_path = goldens.join(format!("{name}.txt"));
        let Ok(golden) = fs::read_to_string(&golden_path) else {
            eprintln!("  ?  {name}: no golden (run `xtask bless-echo`)");
            continue;
        };
        total += 1;
        let expected: Vec<String> = golden.lines().map(|s| s.to_string()).collect();
        let actual = openrscad_echo(&case);

        if expected == actual {
            pass += 1;
        } else {
            failures.push((name, expected, actual));
        }
    }

    for (name, expected, actual) in &failures {
        println!("FAIL {name}");
        let max = expected.len().max(actual.len());
        for i in 0..max {
            let e = expected.get(i).map(String::as_str).unwrap_or("<none>");
            let a = actual.get(i).map(String::as_str).unwrap_or("<none>");
            if e != a {
                println!("   - openscad: {e}");
                println!("   + openrscad:    {a}");
            }
        }
    }

    let pct = if total == 0 {
        0.0
    } else {
        pass as f64 / total as f64 * 100.0
    };
    println!("\necho oracle: {pass}/{total} passed ({pct:.0}%)");
    pass == total
}

// ---- geometry oracle --------------------------------------------------
//
// `bless-geom` renders each `corpus/geom/*.scad` with OpenSCAD 2024.12 (dev
// machine, clean-room: binary mesh output only), computes tolerance-based
// metrics, and writes `corpus/golden/geom/<case>.txt`. `geom` renders each case
// with openrscad's native pipeline, computes the *same* metrics, and diffs them
// against the committed golden — no OpenSCAD needed, so it runs in CI.

/// Default volume tolerance (±0.1%) and its absolute floor for near-empty solids.
const VOL_REL: f64 = 0.001;
const VOL_ABS: f64 = 1e-6;
/// Default bbox / centroid tolerance (±0.01 mm).
const BBOX_ABS: f64 = 0.01;

/// Tolerance-based mesh metrics, computed identically for OpenSCAD's exported
/// STL and openrscad's native render so the two are directly comparable.
struct GeomMetrics {
    volume: f64,
    bbox: Option<([f64; 3], [f64; 3])>,
    centroid: Option<[f64; 3]>,
    components: usize,
    manifold: bool,
    tris: usize,
}

/// Per-case comparison knobs, parsed from `// oracle: …` comments in the `.scad`.
struct Directives {
    pin_tris: bool,
    vol_tol: f64,
    bbox_tol: f64,
}

fn parse_directives(src: &str) -> Directives {
    let mut d = Directives {
        pin_tris: false,
        vol_tol: VOL_REL,
        bbox_tol: BBOX_ABS,
    };
    for line in src.lines() {
        let Some(rest) = line.trim().strip_prefix("// oracle:") else {
            continue;
        };
        let toks: Vec<&str> = rest.split_whitespace().collect();
        let mut i = 0;
        while i < toks.len() {
            match toks[i] {
                "tris" => {
                    d.pin_tris = true;
                    i += 1;
                }
                "vol-tol" => {
                    if let Some(v) = toks.get(i + 1).and_then(|s| s.parse().ok()) {
                        d.vol_tol = v;
                    }
                    i += 2;
                }
                "bbox-tol" => {
                    if let Some(v) = toks.get(i + 1).and_then(|s| s.parse().ok()) {
                        d.bbox_tol = v;
                    }
                    i += 2;
                }
                _ => i += 1,
            }
        }
    }
    d
}

fn metrics(mesh: &Mesh) -> GeomMetrics {
    let (verts, tris) = weld(mesh);
    GeomMetrics {
        volume: mesh.volume(),
        bbox: mesh.bbox(),
        centroid: centroid(mesh),
        components: components(&verts, &tris),
        manifold: is_manifold(&tris),
        tris: mesh.tris.len(),
    }
}

/// Dedup vertices by rounded position (1e-6, mirroring `Mesh::from_stl`) and drop
/// triangles that become degenerate, so manifold/component metrics are
/// implementation-agnostic across OpenSCAD's triangle soup and openrscad's mesh.
fn weld(mesh: &Mesh) -> (Vec<[f64; 3]>, Vec<[u32; 3]>) {
    use std::collections::HashMap;
    let key = |p: [f64; 3]| {
        [
            (p[0] * 1e6).round() as i64,
            (p[1] * 1e6).round() as i64,
            (p[2] * 1e6).round() as i64,
        ]
    };
    let mut map: HashMap<[i64; 3], u32> = HashMap::new();
    let mut verts: Vec<[f64; 3]> = Vec::new();
    let mut remap = vec![0u32; mesh.verts.len()];
    for (i, &p) in mesh.verts.iter().enumerate() {
        let id = *map.entry(key(p)).or_insert_with(|| {
            verts.push(p);
            (verts.len() - 1) as u32
        });
        remap[i] = id;
    }
    let mut tris = Vec::with_capacity(mesh.tris.len());
    for t in &mesh.tris {
        let nt = [
            remap[t[0] as usize],
            remap[t[1] as usize],
            remap[t[2] as usize],
        ];
        if nt[0] != nt[1] && nt[1] != nt[2] && nt[0] != nt[2] {
            tris.push(nt);
        }
    }
    (verts, tris)
}

/// A closed 2-manifold: every undirected edge is shared by exactly two triangles.
/// An empty mesh is vacuously manifold.
fn is_manifold(tris: &[[u32; 3]]) -> bool {
    use std::collections::HashMap;
    if tris.is_empty() {
        return true;
    }
    let mut edges: HashMap<(u32, u32), i32> = HashMap::new();
    for t in tris {
        for (a, b) in [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])] {
            let k = if a < b { (a, b) } else { (b, a) };
            *edges.entry(k).or_default() += 1;
        }
    }
    edges.values().all(|&c| c == 2)
}

fn uf_find(parent: &mut [u32], x: u32) -> u32 {
    let mut r = x;
    while parent[r as usize] != r {
        r = parent[r as usize];
    }
    let mut c = x;
    while parent[c as usize] != r {
        let next = parent[c as usize];
        parent[c as usize] = r;
        c = next;
    }
    r
}

/// Number of connected components (union-find over welded vertices joined by
/// triangle edges). An empty mesh has zero components.
fn components(verts: &[[f64; 3]], tris: &[[u32; 3]]) -> usize {
    if tris.is_empty() {
        return 0;
    }
    let mut parent: Vec<u32> = (0..verts.len() as u32).collect();
    let mut used = vec![false; verts.len()];
    for t in tris {
        for &v in t {
            used[v as usize] = true;
        }
        for (a, b) in [(t[0], t[1]), (t[1], t[2])] {
            let ra = uf_find(&mut parent, a);
            let rb = uf_find(&mut parent, b);
            if ra != rb {
                parent[ra as usize] = rb;
            }
        }
    }
    let mut roots = std::collections::HashSet::new();
    for i in 0..verts.len() as u32 {
        if used[i as usize] {
            roots.insert(uf_find(&mut parent, i));
        }
    }
    roots.len()
}

/// Solid centroid via the tetrahedron-fan integral (same cross-product sum as
/// `signed_volume`). `None` for a zero-volume/empty mesh.
fn centroid(mesh: &Mesh) -> Option<[f64; 3]> {
    let mut vol = 0.0;
    let mut c = [0.0; 3];
    for t in &mesh.tris {
        let a = mesh.verts[t[0] as usize];
        let b = mesh.verts[t[1] as usize];
        let d = mesh.verts[t[2] as usize];
        let cr = [
            b[1] * d[2] - b[2] * d[1],
            b[2] * d[0] - b[0] * d[2],
            b[0] * d[1] - b[1] * d[0],
        ];
        let vt = (a[0] * cr[0] + a[1] * cr[1] + a[2] * cr[2]) / 6.0;
        vol += vt;
        for i in 0..3 {
            c[i] += vt * (a[i] + b[i] + d[i]) / 4.0;
        }
    }
    if vol.abs() < 1e-9 {
        return None;
    }
    Some([c[0] / vol, c[1] / vol, c[2] / vol])
}

fn metrics_to_golden(m: &GeomMetrics) -> String {
    let mut s = String::new();
    s.push_str(&format!("volume {:.6}\n", m.volume));
    if let Some((lo, hi)) = m.bbox {
        s.push_str(&format!(
            "bbox {:.6} {:.6} {:.6} {:.6} {:.6} {:.6}\n",
            lo[0], lo[1], lo[2], hi[0], hi[1], hi[2]
        ));
    }
    if let Some(c) = m.centroid {
        s.push_str(&format!("centroid {:.6} {:.6} {:.6}\n", c[0], c[1], c[2]));
    }
    s.push_str(&format!("components {}\n", m.components));
    s.push_str(&format!("manifold {}\n", m.manifold));
    s.push_str(&format!("tris {}\n", m.tris));
    s
}

struct Golden {
    volume: f64,
    bbox: Option<[f64; 6]>,
    centroid: Option<[f64; 3]>,
    components: usize,
    manifold: bool,
    tris: usize,
}

fn parse_golden(text: &str) -> Option<Golden> {
    let mut volume = None;
    let mut bbox = None;
    let mut centroid = None;
    let mut components = None;
    let mut manifold = None;
    let mut tris = None;
    for line in text.lines() {
        let mut it = line.split_whitespace();
        let nums = |it: std::str::SplitWhitespace| -> Vec<f64> {
            it.filter_map(|s| s.parse().ok()).collect()
        };
        match it.next()? {
            "volume" => volume = it.next()?.parse().ok(),
            "bbox" => {
                let v = nums(it);
                if v.len() == 6 {
                    bbox = Some([v[0], v[1], v[2], v[3], v[4], v[5]]);
                }
            }
            "centroid" => {
                let v = nums(it);
                if v.len() == 3 {
                    centroid = Some([v[0], v[1], v[2]]);
                }
            }
            "components" => components = it.next()?.parse().ok(),
            "manifold" => manifold = Some(it.next()? == "true"),
            "tris" => tris = it.next()?.parse().ok(),
            _ => {}
        }
    }
    Some(Golden {
        volume: volume?,
        bbox,
        centroid,
        components: components?,
        manifold: manifold?,
        tris: tris?,
    })
}

/// Reasons the actual metrics diverge from the golden (empty = pass).
fn compare(g: &Golden, m: &GeomMetrics, d: &Directives) -> Vec<String> {
    let mut f = Vec::new();
    let vtol = (g.volume.abs() * d.vol_tol).max(VOL_ABS);
    if (g.volume - m.volume).abs() > vtol {
        f.push(format!(
            "volume {:.6} vs {:.6} (tol {:.6})",
            m.volume, g.volume, vtol
        ));
    }
    match (g.bbox, m.bbox) {
        (Some(gb), Some((lo, hi))) => {
            let got = [lo[0], lo[1], lo[2], hi[0], hi[1], hi[2]];
            for i in 0..6 {
                if (gb[i] - got[i]).abs() > d.bbox_tol {
                    f.push(format!(
                        "bbox[{i}] {:.4} vs {:.4} (tol {})",
                        got[i], gb[i], d.bbox_tol
                    ));
                }
            }
        }
        (None, None) => {}
        (g, a) => f.push(format!(
            "bbox present: golden {} actual {}",
            g.is_some(),
            a.is_some()
        )),
    }
    match (g.centroid, m.centroid) {
        (Some(gc), Some(c)) => {
            for i in 0..3 {
                if (gc[i] - c[i]).abs() > d.bbox_tol {
                    f.push(format!(
                        "centroid[{i}] {:.4} vs {:.4} (tol {})",
                        c[i], gc[i], d.bbox_tol
                    ));
                }
            }
        }
        (None, None) => {}
        (g, a) => f.push(format!(
            "centroid present: golden {} actual {}",
            g.is_some(),
            a.is_some()
        )),
    }
    if g.components != m.components {
        f.push(format!("components {} vs {}", m.components, g.components));
    }
    if g.manifold != m.manifold {
        f.push(format!("manifold {} vs {}", m.manifold, g.manifold));
    }
    if d.pin_tris && g.tris != m.tris {
        f.push(format!("tris {} vs {}", m.tris, g.tris));
    }
    f
}

/// Render a corpus case with openrscad's native pipeline (imports/`surface` resolve
/// relative to the case's directory, like OpenSCAD).
fn openrscad_mesh(case: &Path) -> Result<Mesh, String> {
    let src = fs::read_to_string(case).map_err(|e| e.to_string())?;
    let dir = case
        .parent()
        .map(|d| d.to_string_lossy().into_owned())
        .unwrap_or_else(|| ".".into());
    let prog = openrscad_syntax::parse(&src).map_err(|e| format!("parse: {}", e.message))?;
    // The oracle exports binary STL, an exact render, so `$preview == false`
    // (the default mode) on both sides.
    let out = openrscad_eval::eval_program_with(&prog, &DiskResolver::default(), &dir)
        .map_err(|e| format!("eval: {}", e.message))?;
    openrscad_geom::render(&out.node).map_err(|e| format!("render: {e}"))
}

fn bless_geom(cases: &Path, goldens: &Path) {
    fs::create_dir_all(goldens).unwrap();
    let tmp = std::env::temp_dir().join("openrscad_geom_bless.stl");
    let mut n = 0;
    for case in scad_cases(cases) {
        let _ = fs::remove_file(&tmp);
        let out = Command::new("openscad")
            .arg("-o")
            .arg(&tmp)
            .args(["--export-format", "binstl"])
            // `roof()` is still gated behind an experimental flag upstream; it is
            // inert for every other case, so enabling it unconditionally is safe.
            .arg("--enable=roof")
            .arg(&case)
            .output()
            .expect("failed to run openscad — is it installed and on PATH?");
        // OpenSCAD writes no file (and exits nonzero) for an empty top-level
        // object — that is a valid "renders to nothing" case (empty mesh).
        let mesh = match fs::read(&tmp) {
            Ok(bytes) if !bytes.is_empty() => Mesh::from_stl(&bytes),
            _ => Mesh::new(),
        };
        let name = case.file_stem().unwrap().to_string_lossy();
        if !out.status.success() && !mesh.tris.is_empty() {
            eprintln!("  !  {name}: openscad exited nonzero but wrote geometry");
        }
        fs::write(
            goldens.join(format!("{name}.txt")),
            metrics_to_golden(&metrics(&mesh)),
        )
        .unwrap();
        n += 1;
    }
    eprintln!("blessed {n} geom goldens into {}", goldens.display());
}

fn check_geom(cases: &Path, goldens: &Path) -> bool {
    let case_list = if cases.is_dir() {
        scad_cases(cases)
    } else {
        Vec::new()
    };
    if case_list.is_empty() {
        eprintln!(
            "geom oracle: no cases in {} — corpus missing or empty",
            cases.display()
        );
        return false;
    }
    let mut pass = 0;
    let mut total = 0;
    let mut failures: Vec<(String, Vec<String>)> = Vec::new();

    for case in case_list {
        let name = case.file_stem().unwrap().to_string_lossy().to_string();
        total += 1;
        let Ok(golden_txt) = fs::read_to_string(goldens.join(format!("{name}.txt"))) else {
            failures.push((name, vec!["no golden (run `xtask bless-geom`)".into()]));
            continue;
        };
        let Some(golden) = parse_golden(&golden_txt) else {
            failures.push((name, vec!["malformed golden".into()]));
            continue;
        };
        let src = fs::read_to_string(&case).unwrap_or_default();
        let directives = parse_directives(&src);
        match openrscad_mesh(&case) {
            Ok(mesh) => {
                let reasons = compare(&golden, &metrics(&mesh), &directives);
                if reasons.is_empty() {
                    pass += 1;
                } else {
                    failures.push((name, reasons));
                }
            }
            Err(e) => failures.push((name, vec![e])),
        }
    }

    for (name, reasons) in &failures {
        println!("FAIL {name}");
        for r in reasons {
            println!("   - {r}");
        }
    }

    let pct = if total == 0 {
        0.0
    } else {
        pass as f64 / total as f64 * 100.0
    };
    println!("\ngeom oracle: {pass}/{total} passed ({pct:.0}%)");
    pass == total && total > 0
}

#[cfg(test)]
mod bosl2_tests {
    use super::*;

    #[test]
    fn duplicate_block_names_keep_distinct_identities() {
        let raw = r#"
[[test]]
name = "same_name"
script = '''assert(true);'''
[[test]]
name = "same_name"
script = '''assert(true);'''
"#;
        let blocks = extract_tests("test_duplicate", raw);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].id.ordinal, 1);
        assert_eq!(blocks[1].id.ordinal, 2);
        assert_eq!(blocks[0].id.name, blocks[1].id.name);
        let ids: BTreeSet<_> = blocks.into_iter().map(|block| block.id).collect();
        assert_eq!(ids.len(), 2, "duplicate names must not collapse identities");
    }

    #[test]
    fn identity_baselines_round_trip_and_reject_duplicates() {
        let raw = "1\ttest_one\n2\ttest_same\n3\ttest_same\n";
        let ids = parse_passing_ids("test_file", raw).unwrap();
        assert_eq!(ids.len(), 3);
        assert!(ids.contains(&Bosl2BlockId {
            file: "test_file".into(),
            ordinal: 3,
            name: "test_same".into(),
        }));
        assert!(parse_passing_ids("test_file", "1\ttest_one\n1\ttest_one\n").is_err());
    }
}
