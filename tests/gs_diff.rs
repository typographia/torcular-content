//! Optional core-PostScript differential suite against a local Ghostscript.
//!
//! Skips cleanly when `gs` is not installed.  This covers the strict
//! `VmMode::PostScript` core (arithmetic, stack, control, loops, dictionaries)
//! rather than PDF rendering.

use std::process::Command;

use torcular_content::ps_vm::{compile_program, parse_ps_program, RunOutcome, Value, Vm};

fn gs_available() -> bool {
    Command::new("gs")
        .arg("--version")
        .output()
        .is_ok_and(|output| output.status.success())
}

fn skip_gs_diff() -> bool {
    std::env::var_os("TORCULAR_SKIP_GS_DIFF").is_some() || !gs_available()
}

fn parse_gs_value(line: &str) -> Option<f64> {
    match line.trim() {
        "true" => Some(1.0),
        "false" => Some(0.0),
        other => other.parse::<f64>().ok(),
    }
}

fn gs_eval(source: &str) -> Option<f64> {
    let output = Command::new("gs")
        .args([
            "-q",
            "-dNODISPLAY",
            "-dBATCH",
            "-dNOPAUSE",
            "-c",
            &format!("{source} == quit"),
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = stdout.lines().rev().find(|line| !line.trim().is_empty())?;
    parse_gs_value(line)
}

fn gs_eval_many(cases: &[String]) -> Option<Vec<f64>> {
    let mut source = String::new();
    for case in cases {
        source.push_str(case);
        source.push_str(" ==\n");
    }
    source.push_str("quit\n");
    let output = Command::new("gs")
        .args(["-q", "-dNODISPLAY", "-dBATCH", "-dNOPAUSE", "-c", &source])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut values = Vec::new();
    for line in stdout.lines() {
        if line.trim().is_empty() {
            continue;
        }
        values.push(parse_gs_value(line)?);
    }
    Some(values)
}

fn vm_eval(source: &str) -> Vec<f32> {
    let tokens = parse_ps_program(source).expect("parse");
    let program = compile_program(&tokens);
    let mut vm = Vm::<()>::default();
    vm.push_compiled(program);
    assert_eq!(
        vm.run().expect("vm run"),
        RunOutcome::Completed,
        "vm did not complete: {source}"
    );
    vm.operands().iter().filter_map(Value::as_number).collect()
}

fn close(left: f64, right: f64) -> bool {
    if left.is_nan() && right.is_nan() {
        return true;
    }
    let scale = 1.0 + left.abs().max(right.abs());
    (left - right).abs() <= 1e-4 * scale
}

fn compare_cases<S: AsRef<str>>(label: &str, cases: &[S]) {
    if skip_gs_diff() {
        return;
    }
    let cases: Vec<String> = cases
        .iter()
        .map(|source| source.as_ref().to_string())
        .collect();
    let expected = match gs_eval_many(&cases) {
        Some(values) if values.len() == cases.len() => values,
        _ => cases
            .iter()
            .map(|source| {
                gs_eval(source)
                    .unwrap_or_else(|| panic!("ghostscript rejected {label} case {source:?}"))
            })
            .collect(),
    };
    for (source, want) in cases.iter().zip(expected) {
        let values = vm_eval(source);
        assert_eq!(
            values.len(),
            1,
            "vm should leave one value for {label} case {source:?}, got {values:?}"
        );
        let actual = f64::from(values[0]);
        assert!(
            close(actual, want),
            "mismatch for {label} case {source:?}: vm={actual} gs={want}"
        );
    }
}

#[test]
fn core_postscript_matches_ghostscript() {
    if skip_gs_diff() {
        return;
    }
    let cases = [
        "2 3 add",
        "10 4 sub",
        "6 7 mul",
        "7 2 div",
        "7 2 idiv",
        "13 5 mod",
        "-5 3 mod",
        "5 -3 mod",
        "-5 -3 mod",
        "2 8 exp",
        "-3 abs",
        "5 neg",
        "9 sqrt",
        "90 sin",
        "0 cos",
        "1 1 atan",
        "1 -1 atan",
        "1 2 3 add add",
        "1 2 3 3 1 roll add add",
        "1 2 2 copy pop add add",
        "1 2 exch sub",
        "1 2 1 index add add",
        "5 3 { 2 mul } repeat",
        "true { 10 } { 20 } ifelse",
        "false { 10 } { 20 } ifelse",
        "0 1 1 4 { add } for",
        "0 [1 2 3] { add } forall",
        "1 2 3 count 4 1 roll pop pop pop",
        "1 2 3 clear count",
        "1 2 mark 3 4 counttomark /n exch def cleartomark pop pop n",
        "1 2 mark 3 4 counttomark cleartomark pop pop count",
        "2 dict dup /a 1 put dup /b 2 put length",
        "3 array dup 0 7 put 0 get",
        "/x 4 def x x mul",
        "/d 2 dict def d /y 5 put d /y get",
        "3 setlinewidth currentlinewidth",
        "2 setlinecap currentlinecap",
        "1 setlinejoin currentlinejoin",
        "4 setmiterlimit currentmiterlimit",
        "0.25 0.5 0.75 setrgbcolor currentrgbcolor add add",
        "0.1 0.2 0.3 0.4 setcmykcolor currentcmykcolor add add add",
        "1 2 moveto currentpoint add",
        "3 setlinewidth gsave 9 setlinewidth grestore currentlinewidth",
        "4.5 setflat currentflat",
        "true setstrokeadjust currentstrokeadjust",
        "false setstrokeadjust currentstrokeadjust",
        "true setoverprint currentoverprint",
        "false setoverprint currentoverprint",
        "0.5 setgray currentrgbcolor add add",
        "0.3 setgray gsave 0.8 setgray grestore currentrgbcolor add add",
        "6 setlinewidth gsave 9 setlinewidth grestore currentlinewidth",
        "3 4 moveto currentpoint add",
        "true setstrokeadjust gsave false setstrokeadjust grestore currentstrokeadjust",
        "true setoverprint gsave false setoverprint grestore currentoverprint",
        "6 3 and",
        "6 3 or",
        "6 not",
        "8 2 bitshift",
        "-8 -2 bitshift",
        "3 cvr",
        "12 5 and 9 3 or add",
    ];
    compare_cases("core", &cases);
}

#[test]
fn numeric_edge_cases_match_ghostscript() {
    if skip_gs_diff() {
        return;
    }
    let cases = [
        "-5 neg",
        "-7 abs",
        "7 3 idiv",
        "7 -3 idiv",
        "-7 3 idiv",
        "-7 -3 idiv",
        "7 3 mod",
        "7 -3 mod",
        "-7 3 mod",
        "-7 -3 mod",
        "2 -2 exp",
        "9 0.5 exp",
        "0 3 exp",
        "-2 3 exp",
        "0 sqrt",
        "0.25 sqrt",
        "2 sqrt",
        "45 sin",
        "60 cos",
        "180 sin",
        "180 cos",
        "1 ln",
        "2 ln",
        "10 log",
        "100 log",
        "2.5 floor",
        "-2.5 floor",
        "2.5 ceiling",
        "-2.5 ceiling",
        "2.9 truncate",
        "-2.9 truncate",
        "0.5 round",
        "2.5 round",
        "3.5 round",
        "1 1 atan",
        "1 -1 atan",
        "-1 1 atan",
        "-1 -1 atan",
        "1 0 atan",
        "0 1 atan",
        "3.9 cvi",
        "-3.9 cvi",
        "0.5 cvi",
        "4 cvr",
        "-2 cvr",
        "5 5 eq",
        "5 4 ne",
        "5 4 gt",
        "3 3 ge",
        "1 2 lt",
        "3 4 le",
        "5 3 and",
        "5 2 or",
        "1 4 bitshift",
        "16 -2 bitshift",
        "-8 1 bitshift",
        "5 not",
        "-1 not",
        "true false and",
        "false true or",
    ];
    compare_cases("numeric", &cases);
}

#[test]
fn strings_arrays_and_dictionaries_match_ghostscript() {
    if skip_gs_diff() {
        return;
    }
    let cases = [
        "() length",
        "(abc) length",
        "(abc) 0 get",
        "(abc) 2 get",
        "(abc) dup 1 90 put 1 get",
        "0 (abc) {add} forall",
        "0 (xyz) {add} forall",
        "/abcdef length",
        "[1 2 3] length",
        "[1 2 3] 0 get",
        "[1 2 3] 2 get",
        "[1 2 3] dup 1 9 put 1 get",
        "3 array length",
        "3 array dup 1 7 put 1 get",
        "5 array dup 4 11 put 4 get",
        "0 [1 2 3] {add} forall",
        "<< /a 1 /b 2 >> length",
        "<< >> length",
        "<< >> maxlength",
        "3 dict dup /a 1 put dup /b 2 put maxlength",
        "2 dict begin /x 5 def /x 6 store x end",
        "2 dict begin /x 5 def /x 9 store currentdict /x get end",
        "/x 5 def 1 dict begin /x 7 store x end",
        "1 dict dup /a 5 put dup /a undef length",
        "<< /a 1 /b 2 >> /a get",
        "<< /a 1 /b 2 >> /b get",
        "<< /a 1 /b 2 >> /a known",
        "<< /a 1 /b 2 >> /c known",
        "1 dict dup /a 5 put /a get",
        "1 dict dup /a 5 put length",
        "1 dict dup /a 1 put dup /b 2 put length",
        "1 dict dup /a 5 put dup /a undef /a known",
        "1 dict dup /a 5 put dup /a undef length",
        "0 << /a 1 /b 2 >> {exch pop add} forall",
        "2 dict begin /x 5 def currentdict /x get end",
        "2 dict begin /x 5 def x end",
        "1 dict begin /x 1 def /x where {pop 1}{0}ifelse end",
        "/missing where {pop 1}{0}ifelse",
        "1 dict begin countdictstack end countdictstack sub",
        "/s (abc) def s 1 get",
        "/a [4 5] def a 1 get",
        "/y 2 def y y mul",
        "(\\101\\102) 0 get",
        "<4142> length",
        "<4142> 0 get",
        "<0a0b> 1 get",
        "<< /a (x) >> /a get 0 get",
        "[[1 2] [3 4]] 1 get 0 get",
        "[1 2 3] dup 0 [9] put 0 get 0 get",
        "1 dict dup /a [1 2] put /a get 1 get",
    ];
    compare_cases("strings-arrays-dicts", &cases);
}

#[test]
fn nested_structures_and_stack_mutation_match_ghostscript() {
    if skip_gs_diff() {
        return;
    }
    let cases = [
        "2 dict begin /a 1 def /b 2 def a b add end",
        "1 dict begin /d 1 dict def d /k 7 put d /k get end",
        "[1 2 3 4] dup 1 9 put dup 0 get exch 3 get add",
        "(abc) dup 0 65 put dup 1 get exch 2 get add",
        "/d << /a [1 2 3] /b << /c 4 >> >> def d /a get 1 get d /b get /c get add",
        "/d 2 dict def d /a [1 2] put d /a get dup 0 8 put 0 get",
        "1 2 3 4 3 copy 6 1 roll add add add add add add",
        "1 2 3 4 2 index exch pop exch sub sub sub",
        "5 [1 2 3] { pop dup 2 mul } forall add add add",
        "0 2 dict begin /a 3 def /b 4 def a b mul add end",
        "3 array dup 0 5 put dup 0 get dup 2 mul add",
        "1 dict dup /a << /b 2 >> put dup /a get /b get exch pop",
    ];
    compare_cases("nested-structures", &cases);
}

#[test]
fn control_stack_loops_and_save_restore_match_ghostscript() {
    if skip_gs_diff() {
        return;
    }
    let cases = [
        "true {10}{20} ifelse",
        "false {10}{20} ifelse",
        "1 1 eq {10}{20} ifelse",
        "1 2 lt {10}{20} ifelse",
        "true {7} if",
        "false {999} if 5",
        "{2 3 add} exec",
        "{2 3 add} bind exec",
        "7 3 {3 add} repeat",
        "7 0 {1 add} repeat",
        "0 5 -2 1 {add} for",
        "0 0 0.5 1 {add} for",
        "0 1 1 3 {add} for",
        "0 1 1 5 {dup 2 eq {pop exit} if add} for",
        "0 [1 2 3 4] {dup 2 eq {pop exit} if add} forall",
        "0 /i 0 def {i 4 ge {exit} if i add /i i 1 add def} loop",
        "0 [1 2 3] {add} forall",
        "0 << /a 1 /b 2 >> {exch pop add} forall",
        "1 2 3 count add add add",
        "1 2 mark 3 4 counttomark /n exch def cleartomark add n add",
        "1 2 3 4 2 copy add add add add add",
        "1 2 3 2 index add add add",
        "1 2 3 3 1 roll sub sub",
        "1 2 3 3 -1 roll sub sub",
        "1 2 3 3 2 roll sub sub",
        "1 2 3 3 3 roll sub sub",
        "{1 2 add pop} stopped",
        "{badname pop} stopped",
        "/x 1 def save /s exch def /x 2 def s restore x",
        "/x 1 def save /a exch def /x 2 def save /b exch def /x 3 def b restore a restore x",
        "/a [1 2] def save /s exch def a 0 9 put s restore a 0 get",
        "/a [1 2 3] def save /s1 exch def a 0 9 put save /s2 exch def a 1 8 put s1 restore a 0 get a 1 get add a 2 get add",
        "/d 1 dict def d /k 1 put save /s exch def d /k 9 put s restore d /k get",
        "/x 1 def save /s exch def 2 dict begin /y 3 def end s restore x",
    ];
    compare_cases("control-stack-save", &cases);
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut value = self.0;
        value ^= value << 13;
        value ^= value >> 7;
        value ^= value << 17;
        self.0 = value;
        value
    }

    fn pick(&mut self, count: usize) -> usize {
        (self.next() % count as u64) as usize
    }
}

const INT_LEAVES: &[&str] = &["-7", "-3", "-1", "0", "1", "2", "3", "4", "5", "8", "12"];
const REAL_LEAVES: &[&str] = &[
    "-3.5", "-1.25", "-0.5", "0", "0.25", "0.5", "1", "2", "3.5", "7", "12",
];
const NONZERO_LEAVES: &[&str] = &["-4", "-3", "-2", "-1", "1", "2", "3", "4"];
const NONZERO_REALS: &[&str] = &["-4", "-2", "-0.5", "0.5", "2", "4"];
const POSITIVE_REALS: &[&str] = &["0.25", "1", "2", "4", "9", "10"];
const ANGLES: &[&str] = &[
    "-180", "-90", "-60", "-45", "-30", "0", "30", "45", "60", "90", "180",
];
const EXP_PAIRS: &[&str] = &[
    "2 0.5", "4 0.5", "9 0.5", "2 3", "-2 3", "1.5 2", "0 3", "3 0",
];
const ATAN_PAIRS: &[&str] = &[
    "1 1", "1 -1", "-1 1", "-1 -1", "1 0", "0 1", "-2 3", "5 2", "0.5 -2",
];

fn gen_int_expr(rng: &mut Rng, depth: u32) -> String {
    if depth == 0 || rng.pick(5) == 0 {
        return INT_LEAVES[rng.pick(INT_LEAVES.len())].to_string();
    }
    match rng.pick(10) {
        0..=2 => {
            let left = gen_int_expr(rng, depth - 1);
            let right = gen_int_expr(rng, depth - 1);
            let op = ["add", "sub", "mul"][rng.pick(3)];
            format!("{left} {right} {op}")
        }
        3 | 4 => {
            let left = gen_int_expr(rng, depth - 1);
            let right = NONZERO_LEAVES[rng.pick(NONZERO_LEAVES.len())];
            let op = if rng.pick(2) == 0 { "idiv" } else { "mod" };
            format!("{left} {right} {op}")
        }
        5 => {
            let left = gen_int_expr(rng, depth - 1);
            let shift = rng.pick(7) as i32 - 3;
            format!("{left} {shift} bitshift")
        }
        6 => {
            let left = gen_int_expr(rng, depth - 1);
            let right = gen_int_expr(rng, depth - 1);
            let op = if rng.pick(2) == 0 { "and" } else { "or" };
            format!("{left} {right} {op}")
        }
        7 => {
            let value = gen_int_expr(rng, depth - 1);
            format!("{value} neg")
        }
        8 => {
            let value = gen_int_expr(rng, depth - 1);
            format!("{value} abs")
        }
        _ => {
            let value = gen_int_expr(rng, depth - 1);
            format!("{value} not")
        }
    }
}

fn gen_real_expr(rng: &mut Rng, depth: u32) -> String {
    if depth == 0 || rng.pick(5) == 0 {
        return REAL_LEAVES[rng.pick(REAL_LEAVES.len())].to_string();
    }
    match rng.pick(15) {
        0..=2 => {
            let left = gen_real_expr(rng, depth - 1);
            let right = gen_real_expr(rng, depth - 1);
            let op = ["add", "sub", "mul"][rng.pick(3)];
            format!("{left} {right} {op}")
        }
        3 => {
            let left = gen_real_expr(rng, depth - 1);
            let right = NONZERO_REALS[rng.pick(NONZERO_REALS.len())];
            format!("{left} {right} div")
        }
        4 => {
            let pair = EXP_PAIRS[rng.pick(EXP_PAIRS.len())];
            format!("{pair} exp")
        }
        5 => {
            let value = gen_real_expr(rng, depth - 1);
            format!("{value} neg")
        }
        6 => {
            let value = gen_real_expr(rng, depth - 1);
            format!("{value} abs")
        }
        7 => {
            let value = gen_real_expr(rng, depth - 1);
            format!("{value} floor")
        }
        8 => {
            let value = gen_real_expr(rng, depth - 1);
            format!("{value} ceiling")
        }
        9 => {
            let value = gen_real_expr(rng, depth - 1);
            format!("{value} truncate")
        }
        10 | 11 => {
            let base = POSITIVE_REALS[rng.pick(POSITIVE_REALS.len())];
            let op = ["sqrt", "ln", "log"][rng.pick(3)];
            format!("{base} {op}")
        }
        12 | 13 => {
            let angle = ANGLES[rng.pick(ANGLES.len())];
            let op = if rng.pick(2) == 0 { "sin" } else { "cos" };
            format!("{angle} {op}")
        }
        _ => {
            if rng.pick(2) == 0 {
                let pair = ATAN_PAIRS[rng.pick(ATAN_PAIRS.len())];
                format!("{pair} atan")
            } else {
                let values = [
                    "-0.5", "-1.5", "-2.5", "-3.25", "-4.75", "0.5", "1.5", "2.5", "3.25", "4.75",
                ];
                let value = values[rng.pick(values.len())];
                format!("{value} round")
            }
        }
    }
}

fn gen_conditional(rng: &mut Rng) -> String {
    let left = REAL_LEAVES[rng.pick(REAL_LEAVES.len())];
    let right = REAL_LEAVES[rng.pick(REAL_LEAVES.len())];
    let op = ["eq", "ne", "gt", "ge", "lt", "le"][rng.pick(6)];
    let then_branch = gen_real_expr(rng, 1);
    let else_branch = gen_real_expr(rng, 1);
    format!("{left} {right} {op} {{{then_branch}}} {{{else_branch}}} ifelse")
}

#[test]
fn randomized_expressions_match_ghostscript() {
    if skip_gs_diff() {
        return;
    }
    let mut rng = Rng(0x5eed_cafe_2026);
    let mut cases = Vec::new();
    for _ in 0..20 {
        cases.push(gen_int_expr(&mut rng, 2));
    }
    for _ in 0..20 {
        cases.push(gen_real_expr(&mut rng, 2));
    }
    for _ in 0..20 {
        cases.push(gen_conditional(&mut rng));
    }
    assert_eq!(cases.len(), 60);
    compare_cases("random", &cases);
}

#[test]
fn store_operand_order_matches_ghostscript() {
    compare_cases(
        "store-order",
        &[
            "/x 5 def /x 7 store x",
            "/x 5 def 2 dict begin /x 3 store end x",
        ],
    );
}

#[test]
fn negative_half_round_matches_ghostscript() {
    compare_cases(
        "round-half-up",
        &["-0.5 round", "-1.5 round", "-2.5 round", "-3.5 round"],
    );
}

#[test]
fn dict_maxlength_matches_ghostscript() {
    compare_cases(
        "maxlength",
        &["3 dict maxlength", "1 dict maxlength", "<< >> maxlength"],
    );
}

#[test]
fn exit_in_for_and_forall_matches_ghostscript() {
    compare_cases(
        "exit-for",
        &[
            "0 1 1 5 {dup 3 eq {pop exit} if add} for",
            "0 [1 2 3] {dup 2 eq {pop exit} if add} forall",
        ],
    );
}

/// Compares only the top result value; `stopped` leaves earlier operands
/// below the boolean, exactly as Ghostscript does.
fn compare_top_cases<S: AsRef<str>>(label: &str, cases: &[S]) {
    if skip_gs_diff() {
        return;
    }
    for source in cases {
        let source = source.as_ref();
        let want = gs_eval(source)
            .unwrap_or_else(|| panic!("ghostscript rejected {label} case {source:?}"));
        let tokens = parse_ps_program(source).expect("parse");
        let program = compile_program(&tokens);
        let mut vm = Vm::<()>::default();
        vm.push_compiled(program);
        assert_eq!(
            vm.run().expect("vm run"),
            RunOutcome::Completed,
            "vm did not complete: {source}"
        );
        let actual = vm
            .operands()
            .last()
            .and_then(Value::as_number)
            .unwrap_or_else(|| panic!("vm has no numeric top value for {source:?}"));
        let actual = f64::from(actual);
        assert!(
            close(actual, want),
            "mismatch for {label} case {source:?}: vm={actual} gs={want}"
        );
    }
}

#[test]
fn domain_errors_match_ghostscript() {
    compare_top_cases(
        "domain-errors",
        &[
            "{1 0 div pop} stopped",
            "{1 0 mod pop} stopped",
            "{1 0 idiv pop} stopped",
            "{-1 sqrt pop} stopped",
            "{-1 ln pop} stopped",
            "{0 0 atan pop} stopped",
            "{0 -1 exp pop} stopped",
            "{-2 0.5 exp pop} stopped",
            "{10 400 exp pop} stopped",
            "{5.5 2 mod pop} stopped",
            "{5.5 2 idiv pop} stopped",
            "{1 2.5 bitshift pop} stopped",
            "{(abc) -1 1 getinterval pop} stopped",
            "{(abc) 2 2 getinterval pop} stopped",
            "{(ab) dup 1 (XY) putinterval} stopped",
            "{[1 2] dup 0 [1 2 3] putinterval} stopped",
            "{7 -2 {pop 1} repeat pop} stopped",
        ],
    );
}

#[test]
fn comparison_operators_match_ghostscript() {
    compare_cases(
        "comparison",
        &[
            "(a) (a) eq",
            "(a) (b) eq",
            "(a) (b) lt",
            "(a) (b) gt",
            "(a) (a) le",
            "(ab) (abc) lt",
            "(abc) (abd) lt",
            "(abc) (ab) gt",
            "/a /a eq",
            "/a /b eq",
            "/a /b ne",
            "true true eq",
            "true false eq",
            "true 1 eq",
            "1 true eq",
            "1 1.0 eq",
            "1 (1) eq",
            "null null eq",
            "null 0 eq",
        ],
    );
    compare_top_cases(
        "comparison-errors",
        &[
            "{/a /b lt pop} stopped",
            "{true false lt pop} stopped",
            "{(a) 1 lt pop} stopped",
            "{null null lt pop} stopped",
        ],
    );
}

#[test]
fn collection_index_errors_match_ghostscript() {
    compare_top_cases(
        "collection-index-errors",
        &[
            "{(abc) -1 get pop} stopped",
            "{(abc) 3 get pop} stopped",
            "{[1 2] -1 get pop} stopped",
            "{[1 2] 2 get pop} stopped",
            "{[1 2] 1.5 get pop} stopped",
            "{(abc) dup -1 65 put} stopped",
            "{(abc) dup 3 65 put} stopped",
            "{(abc) dup 1.5 65 put} stopped",
            "{[1 2] dup 2 7 put} stopped",
        ],
    );
}

#[test]
fn string_constructor_and_conversions_match_ghostscript() {
    compare_cases(
        "string-constructor-cvi-cvr",
        &[
            "5 string length",
            "5 string 0 get",
            "2 string dup 0 65 put 0 get",
            "( 12 ) cvi",
            "( -12.7 ) cvi",
            "(1e2) cvr",
            "3.9 cvi",
            "-3.9 cvi",
            "1e10 cvi",
            "(2147483648) cvi",
            "(-2147483649) cvi",
            "1e15 cvi",
            "/x 5 def (x) cvn load",
            "/abcdef 7 def (abcdef) cvn load",
            "(ab) (cd) concatstrings length",
            "(ab) (cd) concatstrings 2 get",
            "(ab) (cd) (ef) concatstrings length",
            "[4 5 6] aload pop add add",
            "1 2 3 3 array astore 1 get",
            "1 2 3 3 array astore length",
            "1 2 3 2 array astore 0 get exch pop",
        ],
    );
    compare_top_cases(
        "string-constructor-errors",
        &[
            "{-1 string pop} stopped",
            "{(abc) cvi pop} stopped",
            "{() cvi pop} stopped",
            "{true cvi pop} stopped",
            "{true cvr pop} stopped",
            "{1 cvn pop} stopped",
            "{1 (a) concatstrings pop} stopped",
            "{(a) 1 concatstrings pop} stopped",
            "{-1 dict pop} stopped",
            "{3.5 dict pop} stopped",
            "{-1 array pop} stopped",
            "{3.5 array pop} stopped",
            "{-1 string pop} stopped",
            "{1.5 string pop} stopped",
            "{1 2 -1 index pop} stopped",
            "{1 2 3 1.5 index pop} stopped",
            "{1 2 3 1.5 copy pop} stopped",
            "{1 2 3 1 1.5 roll pop pop pop} stopped",
            "{1 2 3 2.5 1 roll pop pop pop} stopped",
            "{{pop} 1.5 repeat} stopped",
            "{{pop} -1 repeat} stopped",
            "{1 2 3 array astore} stopped",
            "{1 2 astore pop} stopped",
            "{(a) aload pop} stopped",
        ],
    );
    compare_cases(
        "stack-roll-zero",
        &[
            "1 2 3 0 1 roll pop pop pop 4",
            "1 2 3 4 4 -1 roll pop pop pop pop 5",
        ],
    );
}

#[test]
fn string_interval_and_search_operators_match_ghostscript() {
    compare_cases(
        "string-interval-search",
        &[
            "(abcde) 1 3 getinterval length",
            "(abcde) 1 3 getinterval 0 get",
            "(abcde) 5 0 getinterval length",
            "[1 2 3 4] 1 2 getinterval 0 get",
            "[1 2 3 4] 1 2 getinterval 1 get",
            "(abcde) dup 1 (XY) putinterval 4 get",
            "(abcde) dup 1 (XY) putinterval 2 get",
            "[1 2 3 4] dup 1 [8 9] putinterval 1 get",
            "[1 2 3 4] dup 1 [8 9] putinterval 3 get",
            "(abcde) (cd) search { pop pop length } { pop 0 } ifelse",
            "(abcde) (cd) search { pop length exch pop } { pop 0 } ifelse",
            "(abcde) (zz) search { pop pop 0 } { pop 1 } ifelse",
            "(abcde) () search { pop pop length } { pop 0 } ifelse",
            "(abcde) (ab) anchorsearch { pop length } { pop 0 } ifelse",
            "(abcde) (bc) anchorsearch { pop pop 0 } { pop 1 } ifelse",
            "(abcde) () anchorsearch { pop length } { pop 0 } ifelse",
        ],
    );
}

#[test]
fn large_bitshift_counts_match_ghostscript() {
    compare_cases(
        "bitshift-large",
        &[
            "1 31 bitshift",
            "1 33 bitshift",
            "1 63 bitshift",
            "1 64 bitshift",
            "-8 -31 bitshift",
            "-8 -63 bitshift",
            "-8 -64 bitshift",
        ],
    );
}

#[test]
fn string_save_restore_follows_the_spec_and_ghostscript_keeps_changes() {
    let source = "/a (ab) def save /s exch def a 0 90 put s restore a 0 get";
    assert_eq!(
        vm_eval(source),
        vec![97.0],
        "Torcular restores string contents on restore like arrays and dictionaries"
    );
    if skip_gs_diff() {
        return;
    }
    assert_eq!(
        gs_eval(source),
        Some(90.0),
        "Ghostscript 10.06 keeps the string put across save/restore (recorded known reference quirk)"
    );
}
