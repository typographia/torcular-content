//! Script-level checks for Adobe.PubSec corpus-gate classification.
//!
//! These tests drive the Python corpus scripts with a tiny synthetic corpus
//! and fake Torcular/reference binaries, so they need neither the pinned
//! reference trees nor a built CLI.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root")
}

fn python_available() -> bool {
    Command::new("python3")
        .arg("-c")
        .arg("pass")
        .output()
        .is_ok_and(|output| output.status.success())
}

fn write_executable(path: &Path, body: &str) {
    fs::write(path, body).expect("write script");
    let mut permissions = fs::metadata(path).expect("metadata").permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions).expect("chmod script");
}

struct Fixture {
    dir: PathBuf,
    corpus: PathBuf,
    bin: PathBuf,
    torcular: PathBuf,
    dummy_pdfjs: PathBuf,
    log: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "torcular-pubsec-gate-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let bin = dir.join("bin");
        let corpus = dir.join("corpus");
        fs::create_dir_all(&bin).expect("bin dir");
        fs::create_dir_all(&corpus).expect("corpus dir");
        let torcular = bin.join("torcular");
        let log = dir.join("torcular.log");
        let dummy_pdfjs = dir.join("pdfjs-dump.mjs");
        fs::write(&dummy_pdfjs, "process.exit(1);\n").expect("dummy pdfjs");

        write_executable(
            &torcular,
            &format!(
                r#"#!/usr/bin/env bash
if [ -n "${{FAKE_LOG:-}}" ]; then printf '%s\n' "$*" >> "${{FAKE_LOG}}"; fi
file=""
for arg in "$@"; do
  case "$arg" in
    *.pdf) file="$arg" ;;
  esac
done
base="$(basename "$file")"
case "$base" in
  pubsec.pdf|pubsec_open.pdf|pubsec_golden.pdf)
    echo "torcular layout dump: $file: unsupported security handler: Adobe.PubSec" >&2
    exit 1
    ;;
  symmetric.pdf)
    echo "torcular layout dump: $file: unsupported security handler: Standard" >&2
    exit 1
    ;;
  damaged.pdf)
    echo "torcular layout dump: $file: page tree: document has no catalog" >&2
    exit 1
    ;;
  password.pdf)
    echo "torcular layout dump: $file: password is required" >&2
    exit 1
    ;;
esac
echo "unexpected file $base" >&2
exit 1
"#
            ),
        );

        write_executable(
            &bin.join("node"),
            r#"#!/usr/bin/env bash
for arg in "$@"; do
  case "$arg" in
    *pubsec_open.pdf)
      printf '{"items":[{"str":"Hi","transform":[1,0,0,1,10,10],"hasEOL":false}]}\n'
      exit 0
      ;;
  esac
done
exit 1
"#,
        );

        Self {
            dir,
            corpus,
            bin,
            torcular,
            dummy_pdfjs,
            log,
        }
    }

    fn corpus(&self) -> &Path {
        &self.corpus
    }

    fn add_pdf(&self, name: &str, marker: &[u8]) {
        fs::write(self.corpus().join(name), marker).expect("write pdf stub");
    }

    fn command(&self, script: &str, args: &[&str]) -> Command {
        let mut command = Command::new("python3");
        command
            .arg(repo_root().join("tools").join(script))
            .args(args)
            .current_dir(repo_root());
        let path = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![self.bin.clone()];
        paths.extend(std::env::split_paths(&path));
        command.env("PATH", std::env::join_paths(paths).expect("PATH"));
        command.env("TORCULAR_NO_SCOPE", "1");
        command.env("TORCULAR_SYSTEM_FONTS", "0");
        command.env("FAKE_LOG", &self.log);
        command.env_remove("TORCULAR_PUBSEC_KEY");
        command
    }

    fn run(&self, script: &str, args: &[&str]) -> (i32, String, String) {
        let output = self.command(script, args).output().expect("run script");
        (
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn classify_error_maps_pubsec_and_keeps_symmetric_failures_separate() {
    if !python_available() {
        return;
    }
    let root = repo_root();
    let script = r#"
import importlib.util, pathlib, sys
root = pathlib.Path(sys.argv[1])
expected = {
    "unsupported security handler: Adobe.PubSec": "encryption-key-required",
    "unsupported security handler: Standard": "encryption-unsupported",
    "password is required": "encryption-password",
    "document has no catalog": "damaged",
    "no /Recipients entry matches the supplied key": "encryption-key-invalid",
}
for name in ("text-corpus.py", "layout-items-corpus.py", "golden-corpus.py", "pdfium-text-order.py"):
    spec = importlib.util.spec_from_file_location("gate", root / "tools" / name)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    for message, kind in expected.items():
        actual = module.classify_error(message)
        assert actual == kind, (name, message, actual, kind)
"#;
    let output = Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(&root)
        .output()
        .expect("python classification");
    assert!(
        output.status.success(),
        "classification mismatch: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn text_corpus_skips_pubsec_but_fails_symmetric_encryption() {
    if !python_available() {
        return;
    }
    let fixture = Fixture::new("text");
    fixture.add_pdf("pubsec.pdf", b"%PDF-1.7\n/Adobe.PubSec\n");
    fixture.add_pdf("damaged.pdf", b"%PDF-1.7\n/Encrypt\n");
    let args = [
        "--corpus",
        fixture.corpus().to_str().unwrap(),
        "--limit",
        "10",
        "--torcular",
        fixture.torcular.to_str().unwrap(),
        "--pdfjs",
        fixture.dummy_pdfjs.to_str().unwrap(),
    ];
    let (code, stdout, _) = fixture.run("text-corpus.py", &args);
    assert_eq!(code, 0, "{stdout}");
    assert!(stdout.contains("encryption-key-required: 1"), "{stdout}");
    assert!(stdout.contains("damaged: 1"), "{stdout}");
    assert!(stdout.contains("fail: 0"), "{stdout}");

    let log = fs::read_to_string(&fixture.log).expect("log");
    let pubsec_line = log
        .lines()
        .find(|line| line.contains("pubsec.pdf"))
        .expect("pubsec invocation logged");
    assert!(pubsec_line.contains("--pubsec-key"), "{pubsec_line}");

    let symmetric = Fixture::new("symmetric");
    symmetric.add_pdf("symmetric.pdf", b"%PDF-1.7\n/Encrypt /Standard\n");
    let args = [
        "--corpus",
        symmetric.corpus().to_str().unwrap(),
        "--limit",
        "10",
        "--torcular",
        symmetric.torcular.to_str().unwrap(),
        "--pdfjs",
        symmetric.dummy_pdfjs.to_str().unwrap(),
    ];
    let (code, stdout, _) = symmetric.run("text-corpus.py", &args);
    assert_eq!(code, 1, "{stdout}");
    assert!(stdout.contains("fail: 1"), "{stdout}");
    assert!(stdout.contains("encryption-unsupported"), "{stdout}");
    assert!(!stdout.contains("encryption-key-required"), "{stdout}");

    let symmetric_log = fs::read_to_string(&symmetric.log).expect("log");
    assert!(
        symmetric_log
            .lines()
            .all(|line| !line.contains("--pubsec-key")),
        "{symmetric_log}"
    );
}

#[test]
fn pubsec_error_with_reference_open_is_a_failure() {
    if !python_available() {
        return;
    }
    let fixture = Fixture::new("reference-open");
    fixture.add_pdf("pubsec_open.pdf", b"%PDF-1.7\n/Adobe.PubSec\n");
    let args = [
        "--corpus",
        fixture.corpus().to_str().unwrap(),
        "--limit",
        "10",
        "--torcular",
        fixture.torcular.to_str().unwrap(),
        "--pdfjs",
        fixture.dummy_pdfjs.to_str().unwrap(),
    ];
    let (code, stdout, _) = fixture.run("text-corpus.py", &args);
    assert_eq!(code, 1, "{stdout}");
    assert!(stdout.contains("fail: 1"), "{stdout}");
    assert!(stdout.contains("reference opened"), "{stdout}");
    assert!(!stdout.contains("skip kinds"), "{stdout}");
}

#[test]
fn layout_items_reports_key_required_skip_and_symmetric_failure() {
    if !python_available() {
        return;
    }
    let fixture = Fixture::new("items");
    fixture.add_pdf("pubsec.pdf", b"%PDF-1.7\n/Adobe.PubSec\n");
    fixture.add_pdf("damaged.pdf", b"%PDF-1.7\n/Encrypt\n");
    let args = [
        "--corpus",
        fixture.corpus().to_str().unwrap(),
        "--limit",
        "10",
        "--jobs",
        "1",
        "--torcular",
        fixture.torcular.to_str().unwrap(),
        "--pdfjs",
        fixture.dummy_pdfjs.to_str().unwrap(),
    ];
    let (code, stdout, _) = fixture.run("layout-items-corpus.py", &args);
    assert_eq!(code, 0, "{stdout}");
    assert!(
        stdout.contains("\"encryption_key_required\": 1"),
        "{stdout}"
    );
    assert!(stdout.contains("\"damaged\": 1"), "{stdout}");
    assert!(
        stdout.contains("\"encryption_unsupported\": []"),
        "{stdout}"
    );
    assert!(stdout.contains("\"failed\": []"), "{stdout}");

    let symmetric = Fixture::new("items-symmetric");
    symmetric.add_pdf("symmetric.pdf", b"%PDF-1.7\n/Encrypt /Standard\n");
    let args = [
        "--corpus",
        symmetric.corpus().to_str().unwrap(),
        "--limit",
        "10",
        "--jobs",
        "1",
        "--torcular",
        symmetric.torcular.to_str().unwrap(),
        "--pdfjs",
        symmetric.dummy_pdfjs.to_str().unwrap(),
    ];
    let (code, stdout, _) = symmetric.run("layout-items-corpus.py", &args);
    assert_eq!(code, 1, "{stdout}");
    assert!(
        stdout.contains("\"encryption_unsupported\": [\n    \"symmetric.pdf\"\n  ]")
            || stdout.contains("\"encryption_unsupported\": [\"symmetric.pdf\"]"),
        "{stdout}"
    );
    assert!(
        stdout.contains("\"encryption_key_required\": 0"),
        "{stdout}"
    );
}

#[test]
fn pdfium_text_order_skips_pubsec_but_fails_symmetric_encryption() {
    if !python_available() {
        return;
    }
    let fixture = Fixture::new("order");
    fixture.add_pdf("pubsec.pdf", b"%PDF-1.7\n/Adobe.PubSec\n");
    let fake_pdfium = fixture.bin.join("fake-pdfium");
    write_executable(&fake_pdfium, "#!/usr/bin/env bash\nexit 1\n");
    let args = [
        "--corpus",
        fixture.corpus().to_str().unwrap(),
        "--limit",
        "10",
        "--torcular",
        fixture.torcular.to_str().unwrap(),
        "--pdfium",
        fake_pdfium.to_str().unwrap(),
    ];
    let (code, stdout, _) = fixture.run("pdfium-text-order.py", &args);
    assert_eq!(code, 0, "{stdout}");
    assert!(stdout.contains("encryption-key-required: 1"), "{stdout}");

    let symmetric = Fixture::new("order-symmetric");
    symmetric.add_pdf("symmetric.pdf", b"%PDF-1.7\n/Encrypt /Standard\n");
    let fake_pdfium = symmetric.bin.join("fake-pdfium");
    write_executable(&fake_pdfium, "#!/usr/bin/env bash\nexit 1\n");
    let args = [
        "--corpus",
        symmetric.corpus().to_str().unwrap(),
        "--limit",
        "10",
        "--torcular",
        symmetric.torcular.to_str().unwrap(),
        "--pdfium",
        fake_pdfium.to_str().unwrap(),
    ];
    let (code, stdout, _) = symmetric.run("pdfium-text-order.py", &args);
    assert_eq!(code, 1, "{stdout}");
    assert!(stdout.contains("encryption failures"), "{stdout}");
    assert!(stdout.contains("symmetric.pdf"), "{stdout}");
}
