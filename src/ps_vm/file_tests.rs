use super::*;

fn run_source(vm: &mut Vm<()>, source: &str) -> Result<RunOutcome, VmError> {
    let tokens = parse_ps_program(source).expect("parse");
    vm.push_program(&tokens);
    vm.run()
}

fn run_ok(vm: &mut Vm<()>, source: &str) {
    assert_eq!(
        run_source(vm, source).expect("source should run"),
        RunOutcome::Completed,
        "{source}"
    );
}

fn vm_with_file(name: &str, data: &[u8], readable: bool, writable: bool) -> Vm<()> {
    let mut vm = Vm::<()>::default();
    vm.define_file(name, data, readable, writable);
    vm
}

fn assert_string(value: &Value, expected: &[u8]) {
    match value {
        Value::String(bytes) => assert_eq!(&bytes.borrow()[..], expected),
        other => panic!("expected string {expected:?}, got {other:?}"),
    }
}

#[test]
fn host_file_table_defaults_and_host_readback() {
    let mut vm = Vm::<()>::default();
    assert!(vm.file_exists("%stdin"));
    assert!(vm.file_exists("%stdout"));
    assert!(vm.file_exists("%stderr"));
    assert_eq!(vm.file_contents("%stdin"), Some(&b""[..]));
    assert_eq!(vm.stdout_bytes(), b"");
    assert_eq!(vm.stderr_bytes(), b"");

    vm.define_file("data", b"hello", true, false);
    assert!(vm.file_exists("data"));
    assert_eq!(vm.file_contents("data"), Some(&b"hello"[..]));
    vm.define_file("out", b"", true, true);
    run_ok(&mut vm, "(out) (r+) file dup (hi) writestring closefile");
    assert_eq!(vm.file_contents("out"), Some(&b"hi"[..]));

    run_ok(
        &mut vm,
        "(%stdout) (w) file dup (AB) writestring dup (C) writehexstring closefile",
    );
    assert_eq!(vm.stdout_bytes(), b"AB43");
    assert_eq!(vm.file_contents("%stdout"), Some(&b"AB43"[..]));
    run_ok(&mut vm, "(%stderr) (w) file dup (E) writestring closefile");
    assert_eq!(vm.stderr_bytes(), b"E");
    assert!(vm.remove_file("out"));
    assert!(!vm.file_exists("out"));
    assert!(!vm.remove_file("out"));
}

#[test]
fn file_read_and_eof_operands() {
    let mut vm = vm_with_file("f", b"ab", true, false);
    run_ok(&mut vm, "(f) (r) file /h exch def h read h read h read");
    assert_eq!(
        vm.operands(),
        &[
            Value::Number(97.0),
            Value::Bool(true),
            Value::Number(98.0),
            Value::Bool(true),
            Value::Bool(false),
        ]
    );
}

#[test]
fn readstring_readline_and_readhexstring() {
    let mut vm = vm_with_file("rs", b"abcdef", true, false);
    run_ok(
        &mut vm,
        "(rs) (r) file /h exch def h (012) readstring h (01234) readstring h (0) readstring",
    );
    let operands = vm.operands();
    assert_eq!(operands.len(), 6);
    assert_string(&operands[0], b"abc");
    assert_eq!(operands[1], Value::Bool(true));
    assert_string(&operands[2], b"def");
    assert_eq!(operands[3], Value::Bool(false));
    assert_string(&operands[4], b"");
    assert_eq!(operands[5], Value::Bool(false));

    let mut vm = vm_with_file("mut", b"WXYZ", true, false);
    run_ok(
        &mut vm,
        "(mut) (r) file /h exch def /buf (0123) def h buf readstring pop pop buf",
    );
    assert_eq!(vm.operands().len(), 1);
    assert_string(&vm.operands()[0], b"WXYZ");

    let mut vm = vm_with_file("rl", b"hello\nworld\nlast", true, false);
    run_ok(
        &mut vm,
        "(rl) (r) file /h exch def h (0123456789) readline h (0123456789) readline h (0123456789) readline h (0123456789) readline",
    );
    let operands = vm.operands();
    assert_eq!(operands.len(), 8);
    assert_string(&operands[0], b"hello");
    assert_eq!(operands[1], Value::Bool(true));
    assert_string(&operands[2], b"world");
    assert_eq!(operands[3], Value::Bool(true));
    assert_string(&operands[4], b"last");
    assert_eq!(operands[5], Value::Bool(false));
    assert_string(&operands[6], b"");
    assert_eq!(operands[7], Value::Bool(false));

    let mut vm = vm_with_file("empty-lines", b"\n\nx", true, false);
    run_ok(
        &mut vm,
        "(empty-lines) (r) file /h exch def h (012) readline h (012) readline h (012) readline",
    );
    let operands = vm.operands();
    assert_string(&operands[0], b"");
    assert_eq!(operands[1], Value::Bool(true));
    assert_string(&operands[2], b"");
    assert_eq!(operands[3], Value::Bool(true));
    assert_string(&operands[4], b"x");
    assert_eq!(operands[5], Value::Bool(false));

    let mut vm = vm_with_file("hx", b"0A ff10 2 123G", true, false);
    run_ok(
        &mut vm,
        "(hx) (r) file /h exch def h (01234567) readhexstring h (0) readhexstring",
    );
    let operands = vm.operands();
    assert_eq!(operands.len(), 4);
    assert_string(&operands[0], &[0x0a, 0xff, 0x10, 0x21, 0x23]);
    assert_eq!(operands[1], Value::Bool(false));
    assert_string(&operands[2], b"");
    assert_eq!(operands[3], Value::Bool(false));

    let mut vm = vm_with_file("hx2", b"4142", true, false);
    run_ok(
        &mut vm,
        "(hx2) (r) file /h exch def h (0) readhexstring h read",
    );
    let operands = vm.operands();
    assert_string(&operands[0], b"A");
    assert_eq!(operands[1], Value::Bool(true));
    assert_eq!(operands[2], Value::Number(52.0));
    assert_eq!(operands[3], Value::Bool(true));

    let mut vm = vm_with_file("hx3", b"41aBcD", true, false);
    run_ok(&mut vm, "(hx3) (r) file /h exch def h (012) readhexstring");
    let operands = vm.operands();
    assert_string(&operands[0], &[0x41, 0xab, 0xcd]);
    assert_eq!(operands[1], Value::Bool(true));
}

#[test]
fn write_modes_truncate_append_readwrite_and_seek() {
    let mut vm = vm_with_file("m", b"old", true, true);
    run_ok(
        &mut vm,
        "(m) (w) file /h exch def h (xy) writestring h fileposition h flushfile h closefile",
    );
    assert_eq!(vm.file_contents("m"), Some(&b"xy"[..]));
    assert_eq!(vm.operands(), &[Value::Number(2.0)]);

    let mut vm = vm_with_file("m", b"abc", true, true);
    run_ok(
        &mut vm,
        "(m) (a) file /h exch def h 1 setfileposition h (Z) writestring h fileposition h closefile",
    );
    assert_eq!(vm.file_contents("m"), Some(&b"abcZ"[..]));
    assert_eq!(vm.operands(), &[Value::Number(4.0)]);

    let mut vm = vm_with_file("m", b"abcdef", true, true);
    run_ok(
        &mut vm,
        "(m) (r+) file /h exch def h (01) readstring h (XY) writestring h fileposition h 0 setfileposition h (012345) readstring",
    );
    assert_eq!(vm.file_contents("m"), Some(&b"abXYef"[..]));
    let operands = vm.operands();
    assert_string(&operands[0], b"ab");
    assert_eq!(operands[1], Value::Bool(true));
    assert_eq!(operands[2], Value::Number(4.0));
    assert_string(&operands[3], b"abXYef");
    assert_eq!(operands[4], Value::Bool(true));

    let mut vm = vm_with_file("m", b"abcdef", true, true);
    run_ok(
        &mut vm,
        "(m) (w+) file /h exch def h fileposition h (ok) writestring h 0 setfileposition h (01) readstring h closefile",
    );
    assert_eq!(vm.file_contents("m"), Some(&b"ok"[..]));
    let operands = vm.operands();
    assert_eq!(operands[0], Value::Number(0.0));
    assert_string(&operands[1], b"ok");
    assert_eq!(operands[2], Value::Bool(true));

    let mut vm = vm_with_file("m", b"abc", true, true);
    run_ok(
        &mut vm,
        "(m) (a+) file /h exch def h (Z) writestring h fileposition h 0 setfileposition h (0123) readstring",
    );
    assert_eq!(vm.file_contents("m"), Some(&b"abcZ"[..]));
    let operands = vm.operands();
    assert_eq!(operands[0], Value::Number(4.0));
    assert_string(&operands[1], b"abcZ");
    assert_eq!(operands[2], Value::Bool(true));

    let mut vm = vm_with_file("m", b"", true, true);
    run_ok(
        &mut vm,
        "(m) (w) file /h exch def h (abcdef) writestring h 2 setfileposition h fileposition h closefile",
    );
    assert_eq!(vm.file_contents("m"), Some(&b"abcdef"[..]));
    assert_eq!(vm.operands(), &[Value::Number(2.0)]);

    let mut vm = vm_with_file("m", b"abc", true, true);
    run_ok(
        &mut vm,
        "(m) (r+) file /h exch def h 5 setfileposition h (Z) writestring h fileposition h closefile",
    );
    assert_eq!(
        vm.file_contents("m"),
        Some(&[b'a', b'b', b'c', 0, 0, b'Z'][..])
    );
    assert_eq!(vm.operands(), &[Value::Number(6.0)]);
}

#[test]
fn write_hexstring_and_int_write() {
    let mut vm = vm_with_file("m", b"", true, true);
    run_ok(
        &mut vm,
        "(m) (w) file /h exch def h 65 write h (BC) writestring h (D) writehexstring h closefile",
    );
    assert_eq!(vm.file_contents("m"), Some(&b"ABC44"[..]));
}

#[test]
fn file_errors_closed_and_access_checks() {
    let mut vm = vm_with_file("ro", b"abc", true, false);
    assert!(matches!(
        run_source(&mut vm, "(ro) (w) file"),
        Err(VmError::InvalidAccess(_))
    ));

    let mut vm = vm_with_file("ro", b"abc", true, false);
    run_ok(&mut vm, "(ro) (r) file /h exch def");
    assert!(matches!(
        run_source(&mut vm, "h (x) writestring"),
        Err(VmError::InvalidAccess(_))
    ));
    assert!(matches!(
        run_source(&mut vm, "h 65 write"),
        Err(VmError::InvalidAccess(_))
    ));
    assert!(matches!(
        run_source(&mut vm, "h (x) writehexstring"),
        Err(VmError::InvalidAccess(_))
    ));

    let mut vm = vm_with_file("wo", b"", false, true);
    assert!(matches!(
        run_source(&mut vm, "(wo) (r) file"),
        Err(VmError::InvalidAccess(_))
    ));

    let mut vm = vm_with_file("wo", b"", false, true);
    run_ok(&mut vm, "(wo) (w) file /h exch def");
    assert!(matches!(
        run_source(&mut vm, "h read"),
        Err(VmError::InvalidAccess(_))
    ));
    assert!(matches!(
        run_source(&mut vm, "h (012) readstring"),
        Err(VmError::InvalidAccess(_))
    ));
    assert!(matches!(
        run_source(&mut vm, "h (012) readline"),
        Err(VmError::InvalidAccess(_))
    ));
    assert!(matches!(
        run_source(&mut vm, "h (012) readhexstring"),
        Err(VmError::InvalidAccess(_))
    ));

    let mut vm = vm_with_file("bad", b"", true, true);
    assert!(matches!(
        run_source(&mut vm, "(bad) (q) file"),
        Err(VmError::InvalidAccess(_))
    ));
    assert!(matches!(
        run_source(&mut vm, "(missing) (r) file"),
        Err(VmError::UndefinedFilename(_))
    ));
    assert!(matches!(
        run_source(&mut vm, "(bad) (r) file /h exch def h -1 setfileposition"),
        Err(VmError::RangeError(_))
    ));
    assert!(matches!(
        run_source(&mut vm, "(bad) (r) file /h exch def h () readstring"),
        Err(VmError::RangeError(_))
    ));
    assert!(matches!(
        run_source(&mut vm, "(bad) (r) file /h exch def h () readline"),
        Err(VmError::RangeError(_))
    ));
    assert!(matches!(
        run_source(&mut vm, "(bad) (r) file /h exch def h () readhexstring"),
        Err(VmError::RangeError(_))
    ));
    assert!(matches!(
        run_source(&mut vm, "1 dict read"),
        Err(VmError::TypeMismatch(_))
    ));
    assert!(matches!(
        run_source(&mut vm, "1 file"),
        Err(VmError::TypeMismatch(_))
    ));

    let mut line_vm = vm_with_file("line", b"abcdef\n", true, false);
    assert!(matches!(
        run_source(&mut line_vm, "(line) (r) file /h exch def h (012) readline"),
        Err(VmError::RangeError(_))
    ));

    for source in [
        "h read",
        "h (0) readstring",
        "h (0) readline",
        "h (0) readhexstring",
        "h (x) writestring",
        "h 65 write",
        "h (x) writehexstring",
        "h fileposition",
        "h 0 setfileposition",
        "h flushfile",
    ] {
        let mut vm = vm_with_file("closed", b"abc", true, true);
        run_ok(
            &mut vm,
            "(closed) (r+) file /h exch def h closefile h closefile",
        );
        let error = run_source(&mut vm, source).expect_err(source);
        assert!(
            matches!(error, VmError::InvalidAccess(_)),
            "{source}: {error:?}"
        );
    }
}

#[test]
fn status_currentfile_and_delete_rename() {
    let mut vm = vm_with_file("f", b"x", true, true);
    run_ok(
        &mut vm,
        "(f) status /exists exch def (missing) status /missing exch def (f) (r) file /h exch def h status /open exch def h closefile h status /after exch def exists missing open after",
    );
    assert_eq!(
        vm.operands(),
        &[
            Value::Bool(true),
            Value::Bool(false),
            Value::Bool(true),
            Value::Bool(false)
        ]
    );

    let mut vm = Vm::<()>::default();
    vm.define_file("%stdin", b"input", true, false);
    run_ok(&mut vm, "currentfile read");
    assert_eq!(vm.operands(), &[Value::Number(105.0), Value::Bool(true)]);
    run_ok(&mut vm, "currentfile (0123) readstring");
    let operands = vm.operands();
    assert_string(&operands[2], b"nput");
    assert_eq!(operands[3], Value::Bool(true));
    run_ok(&mut vm, "currentfile (0) readstring");
    let operands = vm.operands();
    assert_string(&operands[4], b"");
    assert_eq!(operands[5], Value::Bool(false));

    let mut vm = Vm::<()>::default();
    run_ok(&mut vm, "currentfile read");
    assert_eq!(vm.operands(), &[Value::Bool(false)]);

    let mut vm = vm_with_file("old", b"keep", true, true);
    run_ok(&mut vm, "(old) (new) renamefile");
    assert!(!vm.file_exists("old"));
    assert_eq!(vm.file_contents("new"), Some(&b"keep"[..]));
    run_ok(&mut vm, "(new) (r) file (0123) readstring");
    assert_string(&vm.operands()[0], b"keep");
    assert_eq!(vm.operands()[1], Value::Bool(true));
    run_ok(&mut vm, "(new) deletefile");
    assert!(!vm.file_exists("new"));
    run_ok(&mut vm, "(new) status");
    assert_eq!(vm.operands().last(), Some(&Value::Bool(false)));

    let mut vm = vm_with_file("ro", b"x", true, false);
    assert!(matches!(
        run_source(&mut vm, "(ro) deletefile"),
        Err(VmError::InvalidAccess(_))
    ));
    assert!(matches!(
        run_source(&mut vm, "(ro) (other) renamefile"),
        Err(VmError::InvalidAccess(_))
    ));
    let mut vm = Vm::<()>::default();
    assert!(matches!(
        run_source(&mut vm, "(missing) deletefile"),
        Err(VmError::UndefinedFilename(_))
    ));
    assert!(matches!(
        run_source(&mut vm, "(%stdout) deletefile"),
        Err(VmError::InvalidAccess(_))
    ));
    assert!(matches!(
        run_source(&mut vm, "(%stdin) (x) renamefile"),
        Err(VmError::InvalidAccess(_))
    ));
}

#[test]
fn save_restore_preserves_and_rolls_back_file_state() {
    let mut vm = vm_with_file("sf", b"abc", true, true);
    run_ok(
        &mut vm,
        "(sf) (r+) file /h exch def h 1 setfileposition save /s exch def h (Z) writestring h fileposition s restore h fileposition h status",
    );
    assert_eq!(vm.file_contents("sf"), Some(&b"abc"[..]));
    assert_eq!(
        vm.operands(),
        &[Value::Number(2.0), Value::Number(1.0), Value::Bool(true)]
    );
    run_ok(&mut vm, "h (Q) writestring");
    assert_eq!(vm.file_contents("sf"), Some(&b"aQc"[..]));
}

#[test]
fn gsave_keeps_file_state() {
    let mut vm = vm_with_file("gf", b"", true, true);
    run_ok(
        &mut vm,
        "(gf) (r+) file /h exch def h (X) writestring gsave h (Y) writestring grestore h fileposition h status",
    );
    assert_eq!(vm.file_contents("gf"), Some(&b"XY"[..]));
    assert_eq!(vm.operands(), &[Value::Number(2.0), Value::Bool(true)]);
}

#[test]
fn checkpoint_roundtrip_preserves_file_table_and_handles() {
    let program = compile_program(
        &parse_ps_program(
            "(cf) (r+) file /h exch def h 1 setfileposition h (X) writestring h 2 setfileposition",
        )
        .expect("parse"),
    );
    let mut vm = Vm::<()>::default();
    vm.define_file("cf", b"data", true, true);
    vm.push_compiled(Arc::clone(&program));
    assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
    assert_eq!(vm.file_contents("cf"), Some(&b"dXta"[..]));

    let checkpoint = vm.checkpoint();
    let bytes = checkpoint.encode().expect("encode PSVC");
    assert_eq!(&bytes[..4], b"PSVC");
    assert_eq!(
        u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
        21
    );
    let decoded = VmCheckpoint::<()>::decode(&bytes).expect("decode PSVC");
    let mut restored = Vm::<()>::default();
    restored.restore_checkpoint(decoded);
    assert_eq!(restored.file_contents("cf"), Some(&b"dXta"[..]));
    restored.push_program(
        &parse_ps_program("h (01) readstring h fileposition h status h (Y) writestring")
            .expect("parse"),
    );
    assert_eq!(restored.run().unwrap(), RunOutcome::Completed);
    let operands = restored.operands();
    assert_string(&operands[0], b"ta");
    assert_eq!(operands[1], Value::Bool(true));
    assert_eq!(operands[2], Value::Number(4.0));
    assert_eq!(operands[3], Value::Bool(true));
    assert_eq!(restored.file_contents("cf"), Some(&b"dXtaY"[..]));

    let mut closed_vm = vm_with_file("closed", b"abc", true, true);
    run_ok(
        &mut closed_vm,
        "(%stdout) (w) file dup (hi) writestring closefile (closed) (r+) file /h exch def h closefile",
    );
    let checkpoint = VmCheckpoint::<()>::decode(&closed_vm.checkpoint().encode().expect("encode"))
        .expect("decode");
    let mut restored = Vm::<()>::default();
    restored.restore_checkpoint(checkpoint);
    assert_eq!(restored.stdout_bytes(), b"hi");
    restored.push_program(&parse_ps_program("h status").expect("parse"));
    assert_eq!(restored.run().unwrap(), RunOutcome::Completed);
    assert_eq!(restored.operands().last(), Some(&Value::Bool(false)));
}

#[test]
fn page_snapshot_and_page_content_preserve_file_state() {
    let program = compile_program(
        &parse_ps_program(
            "(pf) (r+) file /h exch def h 1 setfileposition h (X) writestring h 2 setfileposition",
        )
        .expect("parse"),
    );
    let mut vm = Vm::<()>::default();
    vm.define_file("pf", b"data", true, true);
    vm.push_compiled(Arc::clone(&program));
    assert_eq!(vm.run().unwrap(), RunOutcome::Completed);

    let snapshot = vm.page_snapshot().expect("PSPS");
    assert_eq!(&snapshot.as_bytes()[..4], b"PSPS");
    assert_eq!(snapshot.as_bytes()[4], 18);
    let mut restored = Vm::<()>::with_program((), Arc::clone(&program), VmMode::PostScript);
    restored
        .restore_page_snapshot(&snapshot, Arc::clone(&program))
        .expect("restore PSPS");
    assert_eq!(restored.file_contents("pf"), Some(&b"dXta"[..]));
    restored.push_program(&parse_ps_program("h (01) readstring").expect("parse"));
    assert_eq!(restored.run().unwrap(), RunOutcome::Completed);
    assert_string(&restored.operands()[0], b"ta");
    assert_eq!(restored.operands()[1], Value::Bool(true));

    let content = PageContent::from_vm(&vm).expect("PSPC full");
    let bytes = content.encode().expect("encode PSPC");
    assert_eq!(&bytes[..4], b"PSPC");
    assert_eq!(bytes[4], 20);
    let decoded = PageContent::decode(&bytes).expect("decode PSPC");
    let mut restored = Vm::<()>::default();
    decoded.restore_vm(&mut restored).expect("restore PSPC");
    assert_eq!(restored.file_contents("pf"), Some(&b"dXta"[..]));
    restored.push_program(&parse_ps_program("h (01) readstring").expect("parse"));
    assert_eq!(restored.run().unwrap(), RunOutcome::Completed);
    assert_string(&restored.operands()[0], b"ta");
    assert_eq!(restored.operands()[1], Value::Bool(true));

    let minimal = PageContent::from_vm_minimal(&vm);
    let bytes = minimal.encode().expect("encode minimal PSPC");
    let decoded = PageContent::decode(&bytes).expect("decode minimal PSPC");
    let mut restored = Vm::<()>::default();
    decoded.restore_vm(&mut restored).expect("restore minimal");
    assert_eq!(restored.file_contents("pf"), Some(&b"dXta"[..]));
}

#[test]
fn handle_equality_and_type_checks() {
    let mut vm = vm_with_file("f", b"abc", true, false);
    run_ok(&mut vm, "(f) (r) file dup dup");
    let operands = vm.operands();
    assert_eq!(operands.len(), 3);
    assert_eq!(operands[0], operands[1]);
    assert_eq!(operands[1], operands[2]);
    assert!(matches!(operands[0], Value::Dict(_)));
}

#[test]
fn dict_capacity_survives_checkpoint_snapshot_and_content() {
    let tokens =
        parse_ps_program("/outer 2 dict def outer /inner 5 dict put outer /inner get maxlength")
            .expect("parse");
    let program = compile_program(&tokens);
    let mut vm = Vm::<()>::with_program((), Arc::clone(&program), VmMode::PostScript);
    assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
    assert_eq!(vm.operands(), &[Value::Number(5.0)]);

    let bytes = vm.checkpoint().encode().expect("checkpoint");
    let checkpoint = VmCheckpoint::<()>::decode(&bytes).expect("decode checkpoint");
    let mut restored = Vm::<()>::default();
    restored.restore_checkpoint(checkpoint);
    assert_eq!(
        run_source(&mut restored, "outer /inner get maxlength")
            .expect("checkpoint restore capacity"),
        RunOutcome::Completed
    );
    assert_eq!(restored.operands().last(), Some(&Value::Number(5.0)));

    let snapshot = vm.page_snapshot().expect("page snapshot");
    let mut jumped = Vm::<()>::with_program((), Arc::clone(&program), VmMode::PostScript);
    jumped
        .restore_page_snapshot(&snapshot, Arc::clone(&program))
        .expect("restore page snapshot");
    assert_eq!(
        run_source(&mut jumped, "outer /inner get maxlength").expect("snapshot restore capacity"),
        RunOutcome::Completed
    );
    assert_eq!(jumped.operands().last(), Some(&Value::Number(5.0)));

    let content = PageContent::from_vm(&vm).expect("content");
    let encoded = content.encode().expect("encode page content");
    let decoded = PageContent::decode(&encoded).expect("decode page content");
    let mut content_vm = Vm::<()>::default();
    decoded.restore_vm(&mut content_vm).expect("restore page");
    assert_eq!(
        run_source(&mut content_vm, "outer /inner get maxlength")
            .expect("content restore capacity"),
        RunOutcome::Completed
    );
    assert_eq!(content_vm.operands().last(), Some(&Value::Number(5.0)));
}

#[test]
fn type4_file_operators_are_safe_noops() {
    let mut vm = Vm::<()>::new_type4();
    vm.define_file("tf", b"abc", true, true);
    let tokens = parse_ps_program("(tf) (r+) file").expect("parse");
    vm.push_program(&tokens);
    assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
    assert_eq!(vm.operands().len(), 2);
    assert_string(&vm.operands()[0], b"tf");
    assert_string(&vm.operands()[1], b"r+");
    assert_eq!(vm.file_contents("tf"), Some(&b"abc"[..]));

    let tokens = parse_ps_program(
        "(tf) (w) file pop (tf) (Z) writestring pop pop (tf) deletefile currentfile read closefile",
    )
    .expect("parse");
    let mut vm = Vm::<()>::new_type4();
    vm.define_file("tf", b"abc", true, true);
    vm.push_program(&tokens);
    assert_eq!(vm.run().unwrap(), RunOutcome::Completed);
    assert_eq!(vm.file_contents("tf"), Some(&b"abc"[..]));
    assert!(vm.file_exists("tf"));
}
