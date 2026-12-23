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
    line.trim().parse::<f64>().ok()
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

#[test]
fn core_postscript_matches_ghostscript() {
    if std::env::var_os("TORCULAR_SKIP_GS_DIFF").is_some() || !gs_available() {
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
    ];
    for source in cases {
        let Some(expected) = gs_eval(source) else {
            panic!("ghostscript rejected {source:?}");
        };
        let values = vm_eval(source);
        assert_eq!(
            values.len(),
            1,
            "vm should leave one value for {source:?}, got {values:?}"
        );
        let actual = f64::from(values[0]);
        assert!(
            close(actual, expected),
            "mismatch for {source:?}: vm={actual} gs={expected}"
        );
    }
}
