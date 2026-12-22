//! The CLI contract `docs/specs/cli-reference.md` promises, exercised against
//! the real binary.
//!
//! The audit's P1: the reference documented global flags before the
//! subcommand, per-subcommand `-h`/`--help`, and `-V` with a commit hash — none
//! of which existed. `main` dispatched on `args[1]` alone, so a leading
//! `--config-dir` was reported as an unknown subcommand, `device list --help`
//! *ran* the enumeration, and `org create --help` would have created an org.
//!
//! Every case here is driven from outside the process, so it pins the behaviour
//! a scripter actually sees, not an internal parser.

use std::path::Path;
use std::process::{Command, Output};

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_configuratorlinux"))
        .args(args)
        .output()
        .expect("binary should run")
}

/// Run the binary with `stdin` piped in (used by `--password-stdin`).
fn run_with_stdin(args: &[&str], stdin: &[u8]) -> Output {
    use std::io::Write as _;
    use std::process::Stdio;

    let mut child = Command::new(env!("CARGO_BIN_EXE_configuratorlinux"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("binary should run");
    {
        let mut pipe = child.stdin.take().expect("child stdin");
        pipe.write_all(stdin).expect("write stdin");
    } // dropped → EOF, so the child's read_line returns
    child.wait_with_output().expect("binary should finish")
}

fn tmpdir(tag: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("cli-contract-{tag}-"))
        .tempdir()
        .expect("temp dir")
}

fn stdout_of(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).to_string()
}

#[test]
fn global_flags_are_accepted_before_the_subcommand() {
    let tmp = tmpdir("global");
    let dir = tmp.path().to_string_lossy().to_string();
    let out = run(&["--config-dir", &dir, "--json", "org", "list"]);
    assert!(
        out.status.success(),
        "--config-dir/--json before the verb must work; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = stdout_of(&out);
    let parsed: serde_json::Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("stdout is not JSON ({e}): {stdout}"));
    assert!(
        parsed.as_array().is_some_and(|a| a.is_empty()),
        "an empty store must render as [], got: {stdout}"
    );
}

#[test]
fn no_color_and_verbose_are_accepted_before_the_subcommand() {
    let tmp = tmpdir("nocolor");
    let dir = tmp.path().to_string_lossy().to_string();
    for flag in ["--no-color", "-v", "--verbose"] {
        let out = run(&[flag, "--config-dir", &dir, "config", "where"]);
        assert!(
            out.status.success(),
            "{flag} before the verb must be accepted; stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !String::from_utf8_lossy(&out.stderr).contains("unknown subcommand"),
            "{flag} was dispatched as a subcommand"
        );
    }
}

#[test]
fn version_reports_the_commit_hash_too() {
    for flag in ["-V", "--version"] {
        let out = run(&[flag]);
        assert!(out.status.success(), "{flag} exited non-zero");
        let stdout = stdout_of(&out);
        assert!(
            stdout.contains(&format!("configuratorlinux {}", env!("CARGO_PKG_VERSION"))),
            "{flag} should print name and version, got: {stdout}"
        );
        assert!(
            stdout.contains('(') && stdout.contains(')'),
            "{flag} must print the commit hash in parentheses, got: {stdout}"
        );
    }
}

/// `-h` / `--help` after a verb prints that verb's usage and exits 0.
#[test]
fn every_subcommand_prints_its_own_usage() {
    let cases: &[(&[&str], &str)] = &[
        (&["device", "list", "--help"], "device list"),
        (&["device", "info", "-h"], "device info"),
        (&["device", "pair", "--help"], "device pair"),
        (&["org", "list", "--help"], "org list"),
        (&["org", "create", "--help"], "org create"),
        (&["org", "delete", "--help"], "org delete"),
        (&["org", "update", "--help"], "org update"),
        (&["org", "import", "--help"], "org import"),
        (&["org", "export", "--help"], "org export"),
        (&["enroll", "init", "--help"], "enroll init"),
        (&["enroll", "validate", "--help"], "enroll validate"),
        (&["enroll", "run", "--help"], "enroll run"),
        (&["enroll", "status", "--help"], "enroll status"),
        (&["enroll", "activate", "--help"], "enroll activate"),
        (&["enroll", "re-enroll", "--help"], "enroll re-enroll"),
        (&["profile", "build", "--help"], "profile build"),
        (&["config", "where", "--help"], "config where"),
        (&["config", "capabilities", "--help"], "config capabilities"),
        (&["config", "log", "--help"], "config log"),
    ];
    for (argv, expected) in cases {
        let out = run(argv);
        let stdout = stdout_of(&out);
        assert!(
            out.status.success(),
            "{argv:?} --help must exit 0; stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            stdout.starts_with("usage: configuratorlinux"),
            "{argv:?} --help must print a usage line, got: {stdout}"
        );
        assert!(
            stdout.contains(expected),
            "{argv:?} --help must name the verb ({expected}), got: {stdout}"
        );
    }
}

/// The dangerous half of the same bug: `--help` must not run the verb. With no
/// gate at all, `org create` ignores unknown flags and creates the org.
#[test]
fn org_create_help_creates_nothing() {
    let tmp = tmpdir("help-create");
    let dir = tmp.path().to_string_lossy().to_string();
    let out = run(&[
        "org",
        "create",
        "--name",
        "Should Not Exist",
        "--mdm-url",
        "https://mdm.example.com/mdm",
        "--help",
        "--config-dir",
        &dir,
    ]);
    assert!(
        out.status.success(),
        "org create --help must exit 0, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let orgs = Path::new(&dir).join("orgs");
    let created = std::fs::read_dir(&orgs)
        .map(|d| d.count())
        .unwrap_or_default();
    assert_eq!(
        created,
        0,
        "org create --help created {created} org(s) under {}",
        orgs.display()
    );
}

/// Same for `device list --help`: it used to run the enumeration (and exit 4
/// without usbmuxd). Usage must not depend on a device being attached.
#[test]
fn device_list_help_does_not_enumerate() {
    let out = run(&["device", "list", "--help"]);
    assert!(out.status.success(), "device list --help must exit 0");
    let stdout = stdout_of(&out);
    assert!(
        stdout.contains("device list [--json]"),
        "expected the list usage line, got: {stdout}"
    );
}

/// An unknown flag is a usage error for every verb, and it is caught *before*
/// the verb runs — so a typo cannot have a side effect.
///
/// Two shapes of the old bug: `org list --bogus-flag` exited 0 having
/// ignored the flag, and `org create --name … --mdm-url … --adress "…"`
/// created the org with the address silently dropped (the flag was ignored,
/// not reported). `enroll init --org … --key-typ ecdsa-p256` was worse: it
/// rotated the supervision chain with the default key type.
///
/// Every case here passes a complete, otherwise-valid invocation, so the only
/// thing wrong with it is the flag. The store is asserted unchanged
/// afterwards, not just the exit code.
#[test]
fn every_verb_rejects_an_unknown_flag_without_side_effects() {
    let tmp = tmpdir("unknown-flag");
    let dir = tmp.path().to_string_lossy().to_string();
    let id = "7f3a1e62-9c8b-4d0a-b21e-3f8c1a4d5e6f";
    let udid = "00008110-001234ABCD";

    let cases: &[(&[&str], &str)] = &[
        (&["org", "list", "--json", "--bogus-flag"], "org list"),
        (
            &[
                "org",
                "create",
                "--name",
                "Typo Co",
                "--mdm-url",
                "https://mdm.example.com/mdm",
                "--bogus-flag",
            ],
            "org create",
        ),
        (
            &["org", "update", id, "--name", "Renamed", "--bogus-flag"],
            "org update",
        ),
        (
            &["org", "delete", id, "--yes", "--bogus-flag"],
            "org delete",
        ),
        (
            &["org", "import", "--from", "/tmp/none.json", "--bogus-flag"],
            "org import",
        ),
        (
            &[
                "org",
                "export",
                id,
                "--to",
                "/tmp/out.organization",
                "--bogus-flag",
            ],
            "org export",
        ),
        (
            &["enroll", "init", "--org", id, "--bogus-flag"],
            "enroll init",
        ),
        (
            &["enroll", "validate", "--org", id, "--bogus-flag"],
            "enroll validate",
        ),
        (
            &["enroll", "run", "--org", id, "--udid", udid, "--bogus-flag"],
            "enroll run",
        ),
        (
            &["enroll", "status", "--udid", udid, "--bogus-flag"],
            "enroll status",
        ),
        (
            &["enroll", "activate", "--udid", udid, "--bogus-flag"],
            "enroll activate",
        ),
        (
            &[
                "enroll",
                "re-enroll",
                "--udid",
                udid,
                "--yes",
                "--bogus-flag",
            ],
            "enroll re-enroll",
        ),
        (
            &[
                "profile",
                "build",
                id,
                "--out",
                "/tmp/x.mobileconfig",
                "--bogus-flag",
            ],
            "profile build",
        ),
        (&["device", "list", "--json", "--bogus-flag"], "device list"),
        (&["device", "info", udid, "--bogus-flag"], "device info"),
        (
            &["device", "pair", udid, "--timeout", "5", "--bogus-flag"],
            "device pair",
        ),
        (
            &["config", "where", "--json", "--bogus-flag"],
            "config where",
        ),
        (
            &["config", "capabilities", "--json", "--bogus-flag"],
            "config capabilities",
        ),
        (
            &["config", "log", "--tail", "10", "--bogus-flag"],
            "config log",
        ),
    ];

    for (argv, verb) in cases {
        let mut full: Vec<&str> = argv.to_vec();
        full.push("--config-dir");
        full.push(&dir);
        let out = run(&full);
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();

        assert_eq!(
            out.status.code(),
            Some(2),
            "{argv:?} must exit 2 (user input error); stderr: {stderr}"
        );
        assert!(
            stderr.contains(&format!("unknown flag --bogus-flag for {verb}")),
            "{argv:?} must name the flag and the verb; stderr: {stderr}"
        );
        assert!(
            stderr.contains("usage: configuratorlinux"),
            "{argv:?} must print the usage line; stderr: {stderr}"
        );

        // No side effects. A typo'd flag must never reach a verb that writes:
        // no org created, no chain generated, no profile built.
        assert_eq!(
            orgs_in(Path::new(&dir)),
            0,
            "{argv:?} created state under {dir} despite the unknown flag"
        );
        assert!(
            !Path::new(&dir).join("supervision").exists(),
            "{argv:?} generated a supervision chain despite the unknown flag"
        );
    }
}

/// `--notes` round-trips: `org create --notes` persists it (visible in
/// `org list --json`), and `org update --notes ""` clears it. Before
/// this, the flag was accepted for compatibility and dropped, with a
/// stderr note saying so — the text had nowhere to go.
#[test]
fn org_notes_persist_and_clear() {
    let tmp = tmpdir("notes");
    let dir = tmp.path().to_string_lossy().to_string();

    let out = run(&[
        "org",
        "create",
        "--name",
        "Notes Co",
        "--mdm-url",
        "https://mdm.example.com/mdm",
        "--notes",
        "call before Monday",
        "--config-dir",
        &dir,
    ]);
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        out.status.success(),
        "create must succeed; stderr: {stderr}"
    );
    assert!(
        !stderr.contains("not persisted"),
        "--notes must persist now, not warn; stderr: {stderr}"
    );
    assert_eq!(orgs_in(Path::new(&dir)), 1, "the org should be created");

    // The notes are on disk and in the JSON report.
    let out = run(&["org", "list", "--json", "--config-dir", &dir]);
    let stdout = stdout_of(&out);
    let rows: serde_json::Value = serde_json::from_str(&stdout).expect("list --json parses");
    let id = rows[0]["id"].as_str().expect("row id").to_string();
    assert_eq!(
        rows[0]["notes"], "call before Monday",
        "the create --notes must persist; list: {stdout}"
    );

    // update --notes replaces it.
    let out = run(&[
        "org",
        "update",
        &id,
        "--notes",
        "updated note",
        "--config-dir",
        &dir,
    ]);
    assert!(
        out.status.success(),
        "update --notes must succeed; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = run(&["org", "list", "--json", "--config-dir", &dir]);
    let rows: serde_json::Value =
        serde_json::from_str(&stdout_of(&out)).expect("list --json parses");
    assert_eq!(rows[0]["notes"], "updated note");

    // update --notes "" clears it (documented empty-clears semantics).
    let out = run(&["org", "update", &id, "--notes", "", "--config-dir", &dir]);
    assert!(
        out.status.success(),
        "update --notes '' must succeed; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = run(&["org", "list", "--json", "--config-dir", &dir]);
    let rows: serde_json::Value =
        serde_json::from_str(&stdout_of(&out)).expect("list --json parses");
    assert!(
        rows[0].get("notes").is_none(),
        "cleared notes must not appear in the report: {rows}"
    );
}

/// Count the org JSON files under `<config-dir>/orgs`.
fn orgs_in(dir: &Path) -> usize {
    std::fs::read_dir(dir.join("orgs"))
        .map(|d| {
            d.filter_map(|e| e.ok())
                .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
                .count()
        })
        .unwrap_or(0)
}

/// The verbs whose capability is gated off must refuse with a usage line and
/// exit 2, not pretend to work. No device verb is gated off today (the
/// last stub, EnterRecovery, shipped); this test is the placeholder a
/// future gated verb registers in.
#[test]
fn gated_device_verbs_exit_2_with_usage() {
    // The placeholder's assertion is the inverse of a gated-verb check:
    // `device afc ls` is implemented, so with no matching device it must
    // fail on the *device* path, not the usage gate. Two device-layer
    // failures are legitimate: `not found` (usbmuxd answers, no such
    // device) and `usbmuxd` (no daemon listening on this host — a stale or
    // refusing socket fails one layer earlier). Pinning only the first made
    // this test pass on CI and fail on any box without a running daemon.
    // A future gated verb registers its usage-exit assertion here.
    let argv = &["device", "afc", "ls", "00008110-001234ABCD", "/"][..];
    let out = run(argv);
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    let reached_device = ["not found", "usbmuxd"]
        .iter()
        .any(|marker| stderr.contains(marker));
    assert!(
        reached_device,
        "{argv:?} must fail on the device path, not the usage gate; stderr: {stderr}"
    );
    assert!(
        !stderr.contains("usage: configuratorlinux device"),
        "{argv:?} must not stop at the usage gate; stderr: {stderr}"
    );
}

/// `--level` keeps the messages at or above the named severity.
#[test]
fn config_log_does_not_rotate_or_change_the_log_before_reading_it() {
    let tmp = tmpdir("log-readonly");
    let logs = tmp.path().join("logs");
    std::fs::create_dir_all(&logs).expect("logs dir");
    let log = logs.join("configuratorlinux.log");
    let mut content = "x".repeat(4 * 1024 * 1024 + 10);
    content.push_str("\n2026-01-01T00:00:00.000000Z  INFO target: newest line\n");
    std::fs::write(&log, &content).expect("seed large log");
    let dir = tmp.path().to_string_lossy().to_string();

    let out = run(&["--config-dir", &dir, "config", "log", "--tail", "1"]);
    assert!(
        out.status.success(),
        "config log failed; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout_of(&out).contains("newest line"),
        "the large log must still be readable; got: {}",
        stdout_of(&out)
    );
    assert!(
        !logs.join("configuratorlinux.log.1").exists(),
        "a read-only config log must not rotate the file away"
    );
    assert_eq!(
        std::fs::metadata(&log).unwrap().len(),
        content.len() as u64,
        "the log file must be untouched by reading it"
    );
}

#[test]
fn config_log_level_filters_the_tail() {
    let tmp = tmpdir("log-level");
    let logs = tmp.path().join("logs");
    std::fs::create_dir_all(&logs).expect("logs dir");
    std::fs::write(
        logs.join("configuratorlinux.log"),
        "2026-01-01T00:00:00.000000Z  INFO target: the info line\n\
         2026-01-01T00:00:01.000000Z  WARN target: the warn line\n\
         2026-01-01T00:00:02.000000Z ERROR target: the error line\n",
    )
    .expect("seed log");
    let dir = tmp.path().to_string_lossy().to_string();

    let out = run(&["--config-dir", &dir, "config", "log", "--level", "warn"]);
    assert!(out.status.success());
    let stdout = stdout_of(&out);
    assert!(stdout.contains("the warn line"), "got: {stdout}");
    assert!(stdout.contains("the error line"), "got: {stdout}");
    assert!(
        !stdout.contains("the info line"),
        "--level warn must drop INFO, got: {stdout}"
    );

    // The same tail without a filter still shows everything.
    let out = run(&["--config-dir", &dir, "config", "log"]);
    let stdout = stdout_of(&out);
    assert!(stdout.contains("the info line"), "got: {stdout}");
}

/// An unknown `--level` is a usage error, not a silently ignored flag.
#[test]
fn config_log_rejects_an_unknown_level() {
    let tmp = tmpdir("log-bad-level");
    let dir = tmp.path().to_string_lossy().to_string();
    let out = run(&["--config-dir", &dir, "config", "log", "--level", "loud"]);
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("invalid --level"),
        "the error must name the bad value, got: {stderr}"
    );
}

/// A child that is always reaped, including when an assertion panics.
struct ChildGuard(std::process::Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Wait for one line containing `needle`, or fail the test.
fn next_line_containing(rx: &std::sync::mpsc::Receiver<String>, needle: &str) -> String {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        match rx.recv_timeout(remaining) {
            Ok(line) if line.contains(needle) => return line,
            Ok(_) => {}
            Err(e) => panic!("no line containing {needle:?}: {e}"),
        }
    }
}

/// `--follow` prints the tail it was asked for, then streams lines another
/// process appends. Before this, `--follow` printed a warning and exited.
#[test]
fn config_log_follow_streams_appended_lines() {
    use std::io::{BufRead, Write};

    let tmp = tmpdir("log-follow");
    let logs = tmp.path().join("logs");
    std::fs::create_dir_all(&logs).expect("logs dir");
    let log = logs.join("configuratorlinux.log");
    std::fs::write(&log, "2026-01-01T00:00:00.000000Z  INFO target: seeded\n").expect("seed log");
    let dir = tmp.path().to_string_lossy().to_string();

    let mut child = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_configuratorlinux"))
            .args([
                "--config-dir",
                &dir,
                "config",
                "log",
                "--follow",
                "--tail",
                "5",
            ])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("binary should start"),
    );
    let stdout = child.0.stdout.take().expect("piped stdout");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stdout)
            .lines()
            .map_while(Result::ok)
        {
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    next_line_containing(&rx, "seeded");
    // Give the follower time to seek to EOF after printing the tail, so the
    // append below is a new line rather than one it skipped over.
    std::thread::sleep(std::time::Duration::from_millis(400));
    {
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&log)
            .expect("append to log");
        writeln!(
            file,
            "2026-01-01T00:00:01.000000Z  INFO target: appended-later"
        )
        .expect("append");
    }
    next_line_containing(&rx, "appended-later");
}

/// `--follow` must notice a rename rotation even when the new file is
/// longer than the old read offset (length-only detection missed it).
#[test]
fn config_log_follow_notices_rename_rotation_with_a_longer_file() {
    use std::io::BufRead;

    let tmp = tmpdir("log-follow-rotate");
    let logs = tmp.path().join("logs");
    std::fs::create_dir_all(&logs).expect("logs dir");
    let log = logs.join("configuratorlinux.log");
    std::fs::write(&log, "2026-01-01T00:00:00.000000Z  INFO target: seeded\n")
        .expect("seed log");
    let dir = tmp.path().to_string_lossy().to_string();

    let mut child = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_configuratorlinux"))
            .args([
                "--config-dir",
                &dir,
                "config",
                "log",
                "--follow",
                "--tail",
                "5",
            ])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("binary should start"),
    );
    let stdout = child.0.stdout.take().expect("piped stdout");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stdout)
            .lines()
            .map_while(Result::ok)
        {
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    next_line_containing(&rx, "seeded");
    std::thread::sleep(std::time::Duration::from_millis(400));
    std::fs::rename(&log, logs.join("configuratorlinux.log.1")).expect("rotate log");
    std::fs::write(
        &log,
        "2026-01-01T00:00:01.000000Z  INFO target: rotated-line-that-is-longer-than-the-old-file\n",
    )
    .expect("new log");
    next_line_containing(&rx, "rotated-line");
}

/// `--json` is one document; `--follow` would make it unparseable.
/// `-f` is the documented short spelling and must be accepted (it was
/// missing from the flag table, so `config log -f` exited 2).
#[test]
fn config_log_refuses_to_follow_in_json_mode() {
    let tmp = tmpdir("log-json-follow");
    let dir = tmp.path().to_string_lossy().to_string();
    for flag in ["--follow", "-f"] {
        let out = run(&["--config-dir", &dir, "--json", "config", "log", flag]);
        assert_eq!(out.status.code(), Some(2), "{flag} must be accepted");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("cannot be combined"),
            "{flag} must be refused in JSON mode, not rejected as unknown"
        );
    }
}

/// `--json` changes the output format, not the safety policy. The guard used
/// to be `!yes && !json_mode`, so `enroll re-enroll --json` sent
/// MobileConfigService `EraseDevice` — a factory erase of all content — with
/// no confirmation at all.
#[test]
fn enroll_re_enroll_requires_yes_even_in_json_mode() {
    let tmp = tmpdir("re-enroll-guard");
    let dir = tmp.path().to_string_lossy().to_string();
    let udid = "00008110-001234ABCD";

    for extra in [None, Some("--json")] {
        let mut argv: Vec<&str> = vec![
            "enroll",
            "re-enroll",
            "--udid",
            udid,
            "--config-dir",
            dir.as_str(),
        ];
        if let Some(flag) = extra {
            argv.push(flag);
        }
        let out = run(&argv);
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        assert_eq!(
            out.status.code(),
            Some(2),
            "{argv:?} must refuse without --yes; stderr: {stderr}"
        );
        assert!(
            stderr.contains("refusing to re-enroll") && stderr.contains("--yes"),
            "{argv:?} must explain the confirmation; stderr: {stderr}"
        );
        assert!(
            stderr.contains("ERASE all content and settings"),
            "the refusal must say EraseDevice is a content erase, not a \
             cloud-config clear; stderr: {stderr}"
        );
        // The guard runs before any device access, so there is no result and
        // no device error.
        assert!(
            out.stdout.is_empty(),
            "{argv:?} must not print a result before confirmation"
        );
    }
}

/// The reference's convention: an accepted-but-unimplemented flag must say
/// on stderr that it does nothing. `--yes` on `enroll run` has no
/// confirmation prompt behind it, so it stays a reported no-op;
/// `--mdm-only`/`--no-verify` are implemented now and must NOT be
/// reported as no-ops (and their combination is refused).
#[test]
fn enroll_run_yes_skips_the_confirmation_prompt() {
    let tmp = tmpdir("enroll-yes");
    let dir = tmp.path().to_string_lossy().to_string();
    let id = "7f3a1e62-9c8b-4d0a-b21e-3f8c1a4d5e6f";
    let udid = "00008110-001234ABCD";

    // --yes skips the prompt entirely: no "Proceed?" text and no
    // does-nothing note, then the run proceeds (and fails on the
    // missing device/org path here, which is fine — the point is
    // the prompt was skipped, not that enrollment succeeded).
    let out = run(&[
        "enroll",
        "run",
        "--org",
        id,
        "--udid",
        udid,
        "--yes",
        "--config-dir",
        &dir,
    ]);
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        !stderr.contains("Proceed?"),
        "--yes must skip the confirmation prompt; stderr: {stderr}"
    );
    assert!(
        !stderr.contains("does nothing"),
        "--yes is implemented; it must not be reported as a no-op; stderr: {stderr}"
    );

    // Without --yes (and no stdin answer): the prompt is shown and
    // the run is refused with exit 2 before any device work.
    let out = run(&[
        "enroll",
        "run",
        "--org",
        id,
        "--udid",
        udid,
        "--config-dir",
        &dir,
    ]);
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert_eq!(
        out.status.code(),
        Some(2),
        "an unconfirmed enroll run must be refused; stderr: {stderr}"
    );
    assert!(
        stderr.contains("Proceed?") && stderr.contains("--yes"),
        "the refusal must name the prompt and the flag; stderr: {stderr}"
    );

    // --mdm-only + --no-verify: refused before anything runs.
    let out = run(&[
        "enroll",
        "run",
        "--org",
        id,
        "--udid",
        udid,
        "--mdm-only",
        "--no-verify",
        "--config-dir",
        &dir,
    ]);
    assert_eq!(
        out.status.code(),
        Some(2),
        "--mdm-only --no-verify must be refused; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        stderr.contains("cannot be combined"),
        "the refusal must name the combination; stderr: {stderr}"
    );
}

/// `--intermediate-validity-years` caps the single supervision cert:
/// with `--root-validity-years 20 --intermediate-validity-years 3` the
/// generated chain expires in ~3 years (both `not_after` fields equal,
/// since it is one self-signed cert), and no "does nothing" note is
/// printed. A cap above the root value, or a malformed value, is a
/// usage error (exit 2) — the flag used to be accepted and ignored.
#[test]
fn enroll_init_intermediate_validity_caps_the_cert() {
    let tmp = tmpdir("enroll-intermediate");
    let dir = tmp.path().to_string_lossy().to_string();

    // The org must exist for init to rotate its chain.
    let out = run(&[
        "org",
        "create",
        "--name",
        "Cap Co",
        "--mdm-url",
        "https://mdm.example.com/mdm",
        "--json",
        "--config-dir",
        &dir,
    ]);
    assert!(
        out.status.success(),
        "create must succeed; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let created: serde_json::Value =
        serde_json::from_str(&stdout_of(&out)).unwrap_or(serde_json::json!({}));
    let org_id = created["id"]
        .as_str()
        .expect("create --json must carry the new org id")
        .to_string();

    let out = run(&[
        "enroll",
        "init",
        "--org",
        &org_id,
        "--root-validity-years",
        "20",
        "--intermediate-validity-years",
        "3",
        "--json",
        "--config-dir",
        &dir,
    ]);
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        out.status.success(),
        "init with a cap must succeed; stderr: {stderr}"
    );
    assert!(
        !stderr.contains("--intermediate-validity-years"),
        "the flag is implemented; it must not be reported as a no-op; stderr: {stderr}"
    );
    let report: serde_json::Value =
        serde_json::from_str(&stdout_of(&out)).expect("init --json parses");
    assert_eq!(
        report["root_not_after"], report["intermediate_not_after"],
        "one self-signed cert: both not_afters must agree: {report}"
    );
    // ~3 years out (365*3 days), not the root's 20.
    let expiry = chrono::DateTime::parse_from_rfc3339(report["root_not_after"].as_str().unwrap())
        .expect("not_after is RFC3339");
    let years = (expiry.timestamp() - chrono::Utc::now().timestamp()) as f64 / (365.0 * 86_400.0);
    assert!(
        (2.9..3.1).contains(&years),
        "the cap must govern the cert (~3y), got {years}y: {report}"
    );

    // A cap above the root value is refused.
    let out = run(&[
        "enroll",
        "init",
        "--org",
        &org_id,
        "--root-validity-years",
        "5",
        "--intermediate-validity-years",
        "10",
        "--config-dir",
        &dir,
    ]);
    assert_eq!(
        out.status.code(),
        Some(2),
        "an intermediate cap above the root value must be refused; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // A malformed value is a usage error, not a silent default.
    let out = run(&[
        "enroll",
        "init",
        "--org",
        &org_id,
        "--intermediate-validity-years",
        "abc",
        "--config-dir",
        &dir,
    ]);
    assert_eq!(
        out.status.code(),
        Some(2),
        "a malformed --intermediate-validity-years must be refused; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A malformed integer flag used to fall back to its default (30 s / 20
/// years), and `--timeout 0` was clamped to 1. Both are usage errors now.
#[test]
fn enroll_run_rejects_a_malformed_timeout() {
    let tmp = tmpdir("bad-timeout");
    let dir = tmp.path().to_string_lossy().to_string();
    let id = "7f3a1e62-9c8b-4d0a-b21e-3f8c1a4d5e6f";
    let udid = "00008110-001234ABCD";

    for value in ["abc", "0"] {
        let out = run(&[
            "enroll",
            "run",
            "--org",
            id,
            "--udid",
            udid,
            "--timeout",
            value,
            "--config-dir",
            &dir,
        ]);
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        assert_eq!(
            out.status.code(),
            Some(2),
            "--timeout {value} must be a usage error; stderr: {stderr}"
        );
        assert!(
            stderr.contains("--timeout") && stderr.contains(value),
            "the error must name the flag and value; stderr: {stderr}"
        );
    }
}

/// `enroll init --root-validity-years` feeds `365 × years` into chrono and
/// the cert clock. An absurd value used to overflow and panic (exit 101);
/// it must be a usage error that names the flag and value.
#[test]
fn enroll_init_rejects_an_out_of_range_validity() {
    let tmp = tmpdir("bad-validity");
    let dir = tmp.path().to_string_lossy().to_string();
    let id = "7f3a1e62-9c8b-4d0a-b21e-3f8c1a4d5e6f";

    for value in ["201", "9223372036854775807"] {
        let out = run(&[
            "enroll",
            "init",
            "--org",
            id,
            "--root-validity-years",
            value,
            "--config-dir",
            &dir,
        ]);
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        assert_eq!(
            out.status.code(),
            Some(2),
            "--root-validity-years {value} must be a usage error; stderr: {stderr}"
        );
        assert!(
            stderr.contains("--root-validity-years") && stderr.contains(value),
            "the error must name the flag and value; stderr: {stderr}"
        );
    }
}

/// A Wi-Fi password passed as an argument is visible in `ps` and shell
/// history. `--password-stdin` reads it from the pipe instead, with the
/// same validation as `--password`.
#[test]
fn org_set_wifi_reads_the_password_from_stdin() {
    let tmp = tmpdir("wifi-stdin");
    let dir = tmp.path().to_string_lossy().to_string();

    let create = run(&[
        "org",
        "create",
        "--name",
        "Wifi Co",
        "--mdm-url",
        "https://mdm.example.com/mdm",
        "--json",
        "--config-dir",
        &dir,
    ]);
    let stderr = String::from_utf8_lossy(&create.stderr).to_string();
    assert!(
        create.status.success(),
        "org create failed; stderr: {stderr}"
    );
    let created: serde_json::Value =
        serde_json::from_str(&stdout_of(&create)).expect("org create --json");
    let id = created["id"].as_str().expect("created org id").to_string();

    let base = [
        "org",
        "set-wifi",
        id.as_str(),
        "--ssid",
        "Acme-Corp",
        "--password-stdin",
    ];
    let with_dir = |value: &str| {
        let mut args: Vec<String> = base.iter().map(|s| s.to_string()).collect();
        args.push("--config-dir".into());
        args.push(value.to_string());
        args
    };
    let args = with_dir(&dir);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();

    // An empty line is still "no password": encrypted Wi-Fi needs one.
    let out = run_with_stdin(&args, b"");
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert_eq!(
        out.status.code(),
        Some(2),
        "an empty stdin password must be refused; stderr: {stderr}"
    );
    assert!(stderr.contains("password"), "stderr: {stderr}");

    // A real password on stdin succeeds and is never echoed back.
    let out = run_with_stdin(&args, b"hunter2\r\n");
    let stdout = stdout_of(&out);
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        out.status.success(),
        "--password-stdin must work; stderr: {stderr}"
    );
    assert!(
        !stdout.contains("hunter2") && !stderr.contains("hunter2"),
        "the password must not be echoed; stdout: {stdout} stderr: {stderr}"
    );
}

/// `org update` must apply the contact flags it documents. They were in
/// `known_flags` and the usage line, but the parser had no arms, so they were
/// accepted and silently dropped. An empty string is the documented way to
/// clear a field.
#[test]
fn org_update_applies_and_clears_contact_fields() {
    let tmp = tmpdir("org-update");
    let dir = tmp.path().to_string_lossy().to_string();

    let create = run(&[
        "org",
        "create",
        "--name",
        "Contact Co",
        "--mdm-url",
        "https://mdm.example.com/mdm",
        "--address",
        "1 Infinite Loop",
        "--phone",
        "+1 555 0100",
        "--email",
        "ops@example.com",
        "--json",
        "--config-dir",
        &dir,
    ]);
    let stderr = String::from_utf8_lossy(&create.stderr).to_string();
    assert!(
        create.status.success(),
        "org create failed; stderr: {stderr}"
    );
    let created: serde_json::Value =
        serde_json::from_str(&stdout_of(&create)).expect("org create --json");
    let id = created["id"].as_str().expect("created org id").to_string();
    assert_eq!(created["address"], "1 Infinite Loop");

    let update = run(&[
        "org",
        "update",
        &id,
        "--address",
        "2 Infinite Loop",
        "--phone",
        "",
        "--json",
        "--config-dir",
        &dir,
    ]);
    let stderr = String::from_utf8_lossy(&update.stderr).to_string();
    assert!(
        update.status.success(),
        "org update failed; stderr: {stderr}"
    );
    let patched: serde_json::Value =
        serde_json::from_str(&stdout_of(&update)).expect("org update --json");
    assert_eq!(
        patched["address"], "2 Infinite Loop",
        "--address must be applied, got: {patched}"
    );
    assert!(
        patched.get("phone").is_none(),
        "--phone \"\" must clear the field, got: {patched}"
    );
    assert_eq!(
        patched["email"], "ops@example.com",
        "an unpatched field must keep its value"
    );
}

/// `configuratorlinux device` with no verb used to panic on `args[1..]`; it
/// must be a usage error (exit 2) with the usage on stderr, while
/// `device --help` stays a successful help print on stdout.
#[test]
fn device_without_a_verb_prints_usage_and_exits_2() {
    let out = run(&["device"]);
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert_eq!(
        out.status.code(),
        Some(2),
        "missing verb must be a usage error, not a panic or exit 0; stderr: {stderr}"
    );
    assert!(
        stderr.contains("usage: configuratorlinux device"),
        "usage must go to stderr; stderr: {stderr}"
    );
    assert!(
        out.stdout.is_empty(),
        "a usage error must not print to stdout; stdout: {}",
        stdout_of(&out)
    );
    assert!(!stderr.contains("panicked"), "got: {stderr}");

    let help = run(&["device", "--help"]);
    assert!(
        help.status.success(),
        "device --help must stay exit 0; stderr: {}",
        String::from_utf8_lossy(&help.stderr)
    );
    assert!(
        stdout_of(&help).contains("usage: configuratorlinux device"),
        "help goes to stdout"
    );
}

/// `device info --json <udid>` used to read `args[1]` as the UDID, so the
/// flag became the device and the real UDID was ignored.
#[test]
fn device_info_does_not_treat_a_flag_as_the_udid() {
    let udid = "00008110-001234ABCD";
    let out = run(&["device", "info", "--json", udid]);
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert_ne!(out.status.code(), Some(0), "there is no device to report");
    assert!(
        !stderr.contains("--json"),
        "the flag was used as the UDID; stderr: {stderr}"
    );
}

/// `device pair --timeout` is added to an `Instant`: malformed, zero, or
/// absurd values must be usage errors (the old code accepted `=value` and
/// silently used the 60 s default), in both spellings.
#[test]
fn device_pair_rejects_bad_timeouts() {
    let udid = "00008110-001234ABCD";
    let cases: &[&[&str]] = &[
        &["device", "pair", "--timeout", "abc", udid],
        &["device", "pair", "--timeout", "0", udid],
        &["device", "pair", "--timeout=0", udid],
        &["device", "pair", "--timeout", "999999", udid],
        &["device", "pair", udid, "--timeout"],
    ];
    for argv in cases {
        let out = run(argv);
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        assert_eq!(
            out.status.code(),
            Some(2),
            "{argv:?} must be a usage error; stderr: {stderr}"
        );
        assert!(
            stderr.contains("--timeout"),
            "{argv:?} must name the flag; stderr: {stderr}"
        );
    }
}

/// A value flag at the end of the line used to mean "flag absent" (or ate the
/// next flag). It is a usage error now, and nothing is written.
#[test]
fn dangling_value_flags_exit_2_without_side_effects() {
    let tmp = tmpdir("dangling");
    let dir = tmp.path().to_string_lossy().to_string();
    let id = "7f3a1e62-9c8b-4d0a-b21e-3f8c1a4d5e6f";

    let cases: &[(&[&str], &str)] = &[
        (&["org", "update", id, "--name"], "--name"),
        (
            &[
                "org",
                "create",
                "--name",
                "Dangling Co",
                "--mdm-url",
                "https://mdm.example.com/mdm",
                "--address",
            ],
            "--address",
        ),
        (&["enroll", "init", "--org", id, "--key-type"], "--key-type"),
        (&["enroll", "run", "--org", id, "--udid"], "--udid"),
    ];
    for (argv, flag) in cases {
        let mut full: Vec<&str> = argv.to_vec();
        full.push("--config-dir");
        full.push(dir.as_str());
        let out = run(&full);
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        assert_eq!(
            out.status.code(),
            Some(2),
            "{argv:?} must exit 2; stderr: {stderr}"
        );
        assert!(
            stderr.contains(flag),
            "{argv:?} must name {flag}; stderr: {stderr}"
        );
    }
    assert_eq!(
        orgs_in(Path::new(&dir)),
        0,
        "a dangling value flag must not create state"
    );
}

/// Every value flag accepts the `--flag=value` spelling (previously the gate
/// accepted it but some parsers ignored it).
#[test]
fn equals_form_value_flags_are_honoured() {
    let tmp = tmpdir("equals");
    let dir = tmp.path().to_string_lossy().to_string();

    let create = run(&[
        "org",
        "create",
        "--name=Equals Co",
        "--mdm-url=https://mdm.example.com/mdm",
        "--json",
        "--config-dir",
        &dir,
    ]);
    let stderr = String::from_utf8_lossy(&create.stderr).to_string();
    assert!(
        create.status.success(),
        "org create failed; stderr: {stderr}"
    );
    let created: serde_json::Value =
        serde_json::from_str(&stdout_of(&create)).expect("org create --json");
    assert_eq!(created["name"], "Equals Co");
    let id = created["id"].as_str().expect("id").to_string();

    // Positional before the flag, value in the `=` form.
    let export = run(&[
        "org",
        "export",
        &id,
        &format!("--to={}", tmp.path().join("out.organization").display()),
        "--config-dir",
        &dir,
    ]);
    let stderr = String::from_utf8_lossy(&export.stderr).to_string();
    assert!(
        !stderr.contains("--to"),
        "--to=<path> must be parsed, not reported missing; stderr: {stderr}"
    );

    // `--out=` before the positional: the value must not be the UUID.
    let build = run(&[
        "profile",
        "build",
        &format!("--out={}", tmp.path().join("x.mobileconfig").display()),
        &id,
        "--config-dir",
        &dir,
    ]);
    let stderr = String::from_utf8_lossy(&build.stderr).to_string();
    assert!(
        !stderr.contains("bad UUID") && !stderr.contains("--out"),
        "--out=<path> and the positional must both parse; stderr: {stderr}"
    );

    // The optional-value import flag must accept the `=` spelling too.
    let import = run(&[
        "org",
        "import",
        &format!("--from-ios-enroll={}", tmp.path().display()),
        "--config-dir",
        &dir,
    ]);
    let stderr = String::from_utf8_lossy(&import.stderr).to_string();
    assert!(
        !stderr.contains("one of --from"),
        "--from-ios-enroll=<dir> must count as provided; stderr: {stderr}"
    );
}

/// `--tail`/`-n` share one parser: bad values are usage errors, and
/// `--tail 0 --json` still emits one JSON document; `-n` is accepted.
#[test]
fn config_log_tail_is_strict_and_json_omits_nothing() {
    let tmp = tmpdir("log-tail");
    let logs = tmp.path().join("logs");
    std::fs::create_dir_all(&logs).expect("logs dir");
    std::fs::write(
        logs.join("configuratorlinux.log"),
        "2026-01-01T00:00:00.000000Z  INFO target: first\n\
         2026-01-01T00:00:01.000000Z  INFO target: second\n",
    )
    .expect("seed log");
    let dir = tmp.path().to_string_lossy().to_string();

    for argv in [
        vec![
            "--config-dir",
            dir.as_str(),
            "config",
            "log",
            "--tail",
            "abc",
        ],
        vec!["--config-dir", dir.as_str(), "config", "log", "--tail"],
        vec![
            "--config-dir",
            dir.as_str(),
            "config",
            "log",
            "--tail",
            "99999999999999999999999",
        ],
    ] {
        let out = run(&argv);
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        assert_eq!(
            out.status.code(),
            Some(2),
            "{argv:?} must exit 2; stderr: {stderr}"
        );
        assert!(stderr.contains("--tail"), "got: {stderr}");
    }

    let out = run(&[
        "--config-dir",
        &dir,
        "--json",
        "config",
        "log",
        "--tail",
        "0",
    ]);
    assert!(out.status.success());
    assert_eq!(
        stdout_of(&out).trim(),
        "[]",
        "JSON consumers need one document even for zero lines"
    );

    let out = run(&["--config-dir", &dir, "config", "log", "-n", "1"]);
    assert!(out.status.success(), "-n must be accepted");
    let stdout = stdout_of(&out);
    assert_eq!(
        stdout.lines().count(),
        1,
        "-n 1 must keep only the last line (the run's own log line); got: {stdout}"
    );
}

/// The positional scanner must skip single-dash flags and the values of
/// value-taking flags, whatever the order.
#[test]
fn positionals_survive_flags_before_and_after_them() {
    let tmp = tmpdir("positional");
    let dir = tmp.path().to_string_lossy().to_string();

    let create = run(&[
        "org",
        "create",
        "--name",
        "Positional Co",
        "--mdm-url",
        "https://mdm.example.com/mdm",
        "--json",
        "--config-dir",
        &dir,
    ]);
    let created: serde_json::Value =
        serde_json::from_str(&stdout_of(&create)).expect("org create --json");
    let id = created["id"].as_str().expect("id").to_string();

    // `-v` is a flag, not the UUID.
    let delete = run(&["org", "delete", "-v", &id, "--config-dir", &dir]);
    let stderr = String::from_utf8_lossy(&delete.stderr).to_string();
    assert!(
        !stderr.contains("bad UUID"),
        "-v must not be taken as the UUID; stderr: {stderr}"
    );
    assert!(
        stderr.contains("About to delete org"),
        "the real UUID must be found; stderr: {stderr}"
    );

    // Value flag before the positional: `--to <path> <uuid>`.
    let export = run(&[
        "org",
        "export",
        "--to",
        &tmp.path().join("out.organization").display().to_string(),
        &id,
        "--config-dir",
        &dir,
    ]);
    let stderr = String::from_utf8_lossy(&export.stderr).to_string();
    assert!(
        !stderr.contains("bad UUID"),
        "the --to value must not be taken as the UUID; stderr: {stderr}"
    );
}

/// `--check-mdm` must actually probe hostnames and report a dead endpoint as
/// unreachable (it used to return None for every hostname, which `validate`
/// printed as "not probed" and counted as a pass).
#[test]
fn enroll_validate_reports_an_unreachable_mdm() {
    let tmp = tmpdir("validate-mdm");
    let dir = tmp.path().to_string_lossy().to_string();

    let create = run(&[
        "org",
        "create",
        "--name",
        "Dead MDM",
        "--mdm-url",
        "https://127.0.0.1:1/mdm",
        "--json",
        "--config-dir",
        &dir,
    ]);
    let created: serde_json::Value =
        serde_json::from_str(&stdout_of(&create)).expect("org create --json");
    let id = created["id"].as_str().expect("id").to_string();

    let out = run(&[
        "enroll",
        "validate",
        "--org",
        &id,
        "--check-mdm",
        "--config-dir",
        &dir,
    ]);
    let stdout = stdout_of(&out);
    assert!(
        stdout.contains("unreachable"),
        "--check-mdm must probe and report the dead endpoint; stdout: {stdout}"
    );
    assert_eq!(
        out.status.code(),
        Some(5),
        "a failed check must fail the command"
    );
}

/// `--config-dir` is a value flag like any other: a dangling spelling is a
/// usage error (silently falling back to the real store would write there),
/// and it never becomes the positional.
#[test]
fn config_dir_is_strict_and_never_becomes_the_positional() {
    let tmp = tmpdir("config-dir");
    let dir = tmp.path().to_string_lossy().to_string();

    for argv in [
        vec!["org", "list", "--config-dir"],
        vec!["org", "list", "--config-dir", "--json"],
        vec!["org", "list", "--config-dir="],
    ] {
        let out = run(&argv);
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        assert_eq!(
            out.status.code(),
            Some(2),
            "{argv:?} must be a usage error; stderr: {stderr}"
        );
        assert!(
            stderr.contains("--config-dir"),
            "{argv:?} must name the flag; stderr: {stderr}"
        );
    }

    // An org to update/export.
    let create = run(&[
        "org",
        "create",
        "--name",
        "Config Dir Co",
        "--mdm-url",
        "https://mdm.example.com/mdm",
        "--json",
        "--config-dir",
        &dir,
    ]);
    let stderr = String::from_utf8_lossy(&create.stderr).to_string();
    assert!(
        create.status.success(),
        "org create failed; stderr: {stderr}"
    );
    let created: serde_json::Value =
        serde_json::from_str(&stdout_of(&create)).expect("org create --json");
    let id = created["id"].as_str().expect("id").to_string();

    // `--config-dir DIR` before the positional: DIR must not be read as the
    // UUID. No `--to`, so the next error is the missing export flag.
    let export = run(&["org", "export", "--config-dir", &dir, &id]);
    let stderr = String::from_utf8_lossy(&export.stderr).to_string();
    assert!(
        !stderr.contains("bad UUID"),
        "--config-dir's value must not become the UUID; stderr: {stderr}"
    );
    assert!(
        stderr.contains("--to"),
        "the real missing flag must be reported; stderr: {stderr}"
    );

    // Same for `org update`, both flag orders.
    let update = run(&[
        "org",
        "update",
        "--config-dir",
        &dir,
        &id,
        "--name",
        "Renamed Co",
        "--json",
    ]);
    let stderr = String::from_utf8_lossy(&update.stderr).to_string();
    assert!(
        update.status.success(),
        "--config-dir before the positional must parse; stderr: {stderr}"
    );
    let patched: serde_json::Value =
        serde_json::from_str(&stdout_of(&update)).expect("org update --json");
    assert_eq!(patched["name"], "Renamed Co");

    let update = run(&[
        "org",
        "update",
        &id,
        "--config-dir",
        &dir,
        "--name",
        "Renamed Again",
        "--json",
    ]);
    let stderr = String::from_utf8_lossy(&update.stderr).to_string();
    assert!(
        update.status.success(),
        "--config-dir after the positional must parse; stderr: {stderr}"
    );
    let patched: serde_json::Value =
        serde_json::from_str(&stdout_of(&update)).expect("org update --json");
    assert_eq!(patched["name"], "Renamed Again");
}

/// An expired supervision identity is a certificate error: exit 5, like a
/// missing chain, not the generic 1.
#[test]
fn enroll_run_treats_an_expired_chain_as_a_certificate_error() {
    let tmp = tmpdir("expired-chain");
    let dir = tmp.path().to_string_lossy().to_string();
    let udid = "00008110-001234ABCD";

    let create = run(&[
        "org",
        "create",
        "--name",
        "Expired Co",
        "--mdm-url",
        "https://mdm.example.com/mdm",
        "--json",
        "--config-dir",
        &dir,
    ]);
    let stderr = String::from_utf8_lossy(&create.stderr).to_string();
    assert!(
        create.status.success(),
        "org create failed; stderr: {stderr}"
    );
    let created: serde_json::Value =
        serde_json::from_str(&stdout_of(&create)).expect("org create --json");
    let id = created["id"].as_str().expect("id").to_string();

    let init = run(&["enroll", "init", "--org", &id, "--config-dir", &dir]);
    let stderr = String::from_utf8_lossy(&init.stderr).to_string();
    assert!(
        init.status.success(),
        "enroll init failed; stderr: {stderr}"
    );

    // Age the chain in place; the cert files and fingerprints are unchanged,
    // so `Org::load` still accepts the JSON.
    let json_path = tmp.path().join("orgs").join(format!("{id}.json"));
    let raw = std::fs::read_to_string(&json_path).expect("org json");
    let mut value: serde_json::Value = serde_json::from_str(&raw).expect("org json parses");
    let chain = value
        .get_mut("supervision_chain")
        .and_then(|c| c.as_object_mut())
        .expect("seeded chain");
    for key in ["root_not_after", "intermediate_not_after"] {
        chain.insert(key.into(), serde_json::json!("2020-01-01T00:00:00Z"));
    }
    std::fs::write(&json_path, serde_json::to_vec(&value).unwrap()).expect("rewrite org json");

    let out = run(&[
        "enroll",
        "run",
        "--org",
        &id,
        "--udid",
        udid,
        "--yes",
        "--config-dir",
        &dir,
    ]);
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert_eq!(
        out.status.code(),
        Some(5),
        "an expired identity is a certificate error, not a generic one; \
         stderr: {stderr}"
    );
    assert!(
        stderr.contains("expired") && stderr.contains("enroll init"),
        "the error must explain the expiry and the fix; stderr: {stderr}"
    );
}

/// The leading `--config-dir` obeys the same rules as the per-verb spelling:
/// a flag-like value and an empty path are usage errors, not a silent store at
/// `./--json` or the process cwd.
#[test]
fn global_config_dir_is_strict() {
    for argv in [
        vec!["--config-dir", "--json", "org", "list", "--json"],
        vec!["--config-dir=", "org", "list", "--json"],
        vec!["--config-dir", "", "org", "list", "--json"],
    ] {
        let out = run(&argv);
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        assert_eq!(
            out.status.code(),
            Some(2),
            "{argv:?} must be a usage error; stderr: {stderr}"
        );
        assert!(
            stderr.contains("--config-dir"),
            "{argv:?} must name the flag; stderr: {stderr}"
        );
        assert!(
            stderr.contains("usage:"),
            "{argv:?} must print usage; stderr: {stderr}"
        );
        assert!(
            out.stdout.is_empty(),
            "{argv:?} must not print a result; stdout: {}",
            stdout_of(&out)
        );
    }

    // The normal global spelling still works and parses as JSON.
    let tmp = tmpdir("global-config-strict");
    let dir = tmp.path().to_string_lossy().to_string();
    let out = run(&["--config-dir", &dir, "--json", "org", "list"]);
    assert!(
        out.status.success(),
        "a normal global --config-dir must work; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout_of(&out)).expect("org list --json");
    assert_eq!(parsed, serde_json::json!([]));
}

/// `org export --stdout` (documented in the reference as planned) must emit a
/// `.organization` on stdout that re-imports to the same identity: same UUID,
/// same supervision-cert fingerprint. The bytes are the supervision private
/// key, so the two destinations are exclusive (`--to` vs `--stdout`) and
/// stderr — never stdout — carries the human summary.
#[test]
fn org_export_stdout_round_trips_through_import() {
    let tmp = tmpdir("export-stdout");
    let src = tmp.path().join("src");
    let dst = tmp.path().join("dst");
    let src_dir = src.to_string_lossy().to_string();
    let dst_dir = dst.to_string_lossy().to_string();

    let create = run(&[
        "org",
        "create",
        "--name",
        "Stdout Co",
        "--mdm-url",
        "https://mdm.stdout.example.com/mdm",
        "--json",
        "--config-dir",
        &src_dir,
    ]);
    assert!(
        create.status.success(),
        "org create failed; stderr: {}",
        String::from_utf8_lossy(&create.stderr)
    );
    let created: serde_json::Value =
        serde_json::from_str(&stdout_of(&create)).expect("org create --json");
    let id = created["id"].as_str().expect("id").to_string();

    // ECDSA keeps the test fast; the export path does not depend on the key type.
    let init = run(&[
        "enroll",
        "init",
        "--org",
        &id,
        "--key-type",
        "ecdsa-p256",
        "--config-dir",
        &src_dir,
    ]);
    assert!(
        init.status.success(),
        "enroll init failed; stderr: {}",
        String::from_utf8_lossy(&init.stderr)
    );

    // `--stdout` before the positional must work too (flags and positionals
    // are order-independent everywhere else in this CLI).
    let exported = run(&["org", "export", "--stdout", &id, "--config-dir", &src_dir]);
    let stderr = String::from_utf8_lossy(&exported.stderr).to_string();
    assert!(
        exported.status.success(),
        "org export --stdout failed; stderr: {stderr}"
    );
    assert!(
        exported.stdout.starts_with(b"bplist00"),
        "stdout must be the .organization binary plist, got {} bytes starting {:?}",
        exported.stdout.len(),
        &exported.stdout[..exported.stdout.len().min(8)]
    );
    assert!(
        stderr.contains("to stdout") && stderr.contains(&id),
        "the summary belongs on stderr, naming the org; stderr: {stderr}"
    );

    // Import the piped bytes back into a fresh config dir.
    let file = tmp.path().join("Stdout.organization");
    std::fs::write(&file, &exported.stdout).expect("write piped bytes");
    let import = run(&[
        "org",
        "import",
        "--from",
        &file.to_string_lossy(),
        "--json",
        "--config-dir",
        &dst_dir,
    ]);
    let stderr = String::from_utf8_lossy(&import.stderr).to_string();
    assert!(
        import.status.success(),
        "re-import of the --stdout bytes failed; stderr: {stderr}"
    );
    let imported: serde_json::Value =
        serde_json::from_str(&stdout_of(&import)).expect("org import --json");
    assert_eq!(
        imported["imported"][0]["id"].as_str(),
        Some(id.as_str()),
        "the piped export must keep the org UUID: {imported}"
    );

    // Same cert identity on both sides: the fingerprint recorded in each org
    // JSON must match (the PEM spelling differs, the DER content does not).
    let fingerprint = |dir: &Path| -> String {
        let raw =
            std::fs::read_to_string(dir.join("orgs").join(format!("{id}.json"))).expect("org json");
        let value: serde_json::Value = serde_json::from_str(&raw).expect("org json parses");
        value["supervision_chain"]["root_fingerprint_sha256"]
            .as_str()
            .expect("root fingerprint")
            .to_string()
    };
    assert_eq!(
        fingerprint(&src),
        fingerprint(&dst),
        "the piped export must carry the same supervision identity"
    );
}

/// `--stdout` and `--to` are two destinations for one payload, and `--json`
/// wants stdout for itself: every combination but exactly one is a usage
/// error, and no case may leave partial bytes on stdout.
#[test]
fn org_export_destinations_are_exclusive() {
    let tmp = tmpdir("export-exclusive");
    let dir = tmp.path().to_string_lossy().to_string();
    let create = run(&[
        "org",
        "create",
        "--name",
        "Exclusive Co",
        "--mdm-url",
        "https://mdm.excl.example.com/mdm",
        "--json",
        "--config-dir",
        &dir,
    ]);
    assert!(create.status.success(), "org create failed");
    let created: serde_json::Value =
        serde_json::from_str(&stdout_of(&create)).expect("org create --json");
    let id = created["id"].as_str().expect("id").to_string();

    let target = tmp.path().join("x.organization");
    let target = target.to_string_lossy().to_string();
    for argv in [
        vec!["--to", target.as_str(), "--stdout"],
        vec!["--stdout", "--json"],
        vec![],
    ] {
        let mut args = vec!["org", "export", id.as_str()];
        args.extend(argv.iter().copied());
        args.extend(["--config-dir", dir.as_str()]);
        let out = run(&args);
        assert_eq!(
            out.status.code(),
            Some(2),
            "{argv:?} must be a usage error, not a quiet success"
        );
        assert!(
            out.stdout.is_empty(),
            "{argv:?} must not write bytes to stdout; got {} bytes",
            out.stdout.len()
        );
    }

    // A missing chain is a certificate error (exit 5) and still writes nothing.
    let no_chain = run(&[
        "org",
        "create",
        "--name",
        "No Chain",
        "--mdm-url",
        "https://mdm.nochain.example.com/mdm",
        "--json",
        "--config-dir",
        &dir,
    ]);
    let no_chain: serde_json::Value =
        serde_json::from_str(&stdout_of(&no_chain)).expect("org create --json");
    let no_chain_id = no_chain["id"].as_str().expect("id").to_string();
    let out = run(&[
        "org",
        "export",
        &no_chain_id,
        "--stdout",
        "--config-dir",
        &dir,
    ]);
    assert_eq!(
        out.status.code(),
        Some(5),
        "--stdout without a chain is a certificate error; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty(),
        "a refused export must not leave partial bytes on stdout"
    );
}

/// `device restart` reboots the device, so it must refuse without
/// `--yes` — before touching the device (no usbmuxd round-trip, no
/// stdout result). With `--yes` it proceeds to the device path, which
/// fails here (no usbmuxd in the test env) rather than the usage path:
/// the two exits must stay distinguishable.
#[test]
fn device_restart_refuses_without_yes_before_touching_the_device() {
    for argv in [
        &["device", "restart", "00008110-001234ABCD"][..],
        &["device", "restart", "00008110-001234ABCD", "--json"][..],
    ] {
        let out = run(argv);
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        assert_eq!(
            out.status.code(),
            Some(2),
            "{argv:?} must refuse without --yes; stderr: {stderr}"
        );
        assert!(
            stderr.contains("refusing to restart") && stderr.contains("--yes"),
            "{argv:?} must explain the confirmation; stderr: {stderr}"
        );
        assert!(
            out.stdout.is_empty(),
            "{argv:?} must not print a result before confirmation"
        );
    }

    // With --yes the verb gets past the confirmation guard and fails on
    // the device path (no usbmuxd service in this environment) — never
    // the usage exit, never a success line.
    let out = run(&["device", "restart", "00008110-001234ABCD", "--yes"]);
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        stderr.is_empty() || !stderr.contains("aborted"),
        "--yes must not stop at the confirmation guard; stderr: {stderr}"
    );
    assert_ne!(
        out.status.code(),
        Some(0),
        "--yes must proceed past the prompt (to the device/org path, \
         which fails without usbmuxd — never a silent success); stderr: {stderr}"
    );
    assert!(
        !stderr.contains("refusing to restart"),
        "with --yes there must be no refusal; stderr: {stderr}"
    );
    assert!(
        out.stdout.is_empty(),
        "a failed restart must not print a success result"
    );
}

#[test]
fn enroll_run_confirmation_prompt_refuses_without_yes() {
    let tmp = tmpdir("enroll-run-prompt");
    let dir = tmp.path().to_string_lossy().to_string();
    let udid = "00008110-001234ABCD";
    // A well-formed org id (the prompt resolves it for its label, but
    // the refusal must happen before any device/store touch matters).
    let org_id = "7f3a1e62-9c8b-4d0a-b6d8-3f8c1a4d5e6f";
    let base: Vec<&str> = vec![
        "enroll",
        "run",
        "--org",
        org_id,
        "--udid",
        udid,
        "--config-dir",
        &dir,
    ];

    // Without --yes and without an answer on stdin: the prompt is
    // shown and the run is refused with a usage exit before any
    // device work. (run() inherits no stdin — the child's read hits
    // EOF immediately, which must read as refusal, not consent.)
    let out = run(&base);
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert_eq!(
        out.status.code(),
        Some(2),
        "an unconfirmed enroll run must be refused with exit 2; stderr: {stderr}"
    );
    assert!(
        stderr.contains("Proceed?"),
        "the refusal must name the prompt it asked; stderr: {stderr}"
    );
    assert!(
        stderr.contains("--yes"),
        "the refusal must name the flag that skips it; stderr: {stderr}"
    );
    assert!(
        out.stdout.is_empty(),
        "no step report may print before confirmation"
    );

    // An explicit "n" refuses the same way.
    let out = run_with_stdin(&base, b"n\n");
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert_eq!(
        out.status.code(),
        Some(2),
        "answering no must abort with exit 2; stderr: {stderr}"
    );
    assert!(
        stderr.contains("aborted"),
        "the abort must say so; stderr: {stderr}"
    );

    // With --yes the prompt is skipped entirely: no prompt text, no
    // does-nothing note, and the run proceeds to the device path
    // (which fails here — no usbmuxd — but never as a usage refuse).
    let mut with_yes = base.clone();
    with_yes.push("--yes");
    let out = run(&with_yes);
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        !stderr.contains("Proceed?"),
        "with --yes there must be no prompt; stderr: {stderr}"
    );
    assert!(
        !stderr.contains("does nothing"),
        "the flag is implemented; it must not be reported as a no-op; stderr: {stderr}"
    );
    assert_ne!(
        out.status.code(),
        Some(0),
        "--yes must proceed past the prompt (to the device/org path, \
         which fails without usbmuxd — never a silent success); stderr: {stderr}"
    );
}

/// `org delete` is the documented cleanup path for an org whose JSON
/// fails validation, so it must not refuse to run on one.
#[test]
fn org_delete_removes_a_corrupt_org_file() {
    let tmp = tmpdir("delete-corrupt");
    let dir = tmp.path().to_string_lossy().to_string();
    let create = run(&[
        "org",
        "create",
        "--name",
        "Corrupt Co",
        "--mdm-url",
        "https://mdm.example.com/mdm",
        "--json",
        "--config-dir",
        &dir,
    ]);
    let created: serde_json::Value =
        serde_json::from_str(&stdout_of(&create)).expect("org create --json");
    let id = created["id"].as_str().expect("id").to_string();
    let org_path = tmp.path().join("orgs").join(format!("{id}.json"));
    std::fs::write(&org_path, b"{ not valid json").unwrap();

    let delete = run(&["org", "delete", &id, "--yes", "--config-dir", &dir]);
    assert!(
        delete.status.success(),
        "delete must clean up a corrupt org; stderr: {}",
        String::from_utf8_lossy(&delete.stderr)
    );
    assert!(!org_path.exists(), "the corrupt org JSON must be gone");
}

/// Boolean switches take no value: `--yes=false` must not be read as `--yes`.
#[test]
fn enroll_run_rejects_boolean_flag_with_a_value() {
    let tmp = tmpdir("enroll-yes-false");
    let dir = tmp.path().to_string_lossy().to_string();
    let out = run(&[
        "enroll",
        "run",
        "--org",
        "7f3a1e62-9c8b-4d0a-b6d8-3f8c1a4d5e6f",
        "--udid",
        "00008120-0000000000000000",
        "--yes=false",
        "--config-dir",
        &dir,
    ]);
    assert_eq!(out.status.code(), Some(2), "usage error expected");
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        stderr.contains("boolean flag"),
        "stderr should explain the value is not allowed: {stderr}"
    );
}
