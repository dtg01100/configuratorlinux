//! Smoke test: proves the binary builds and its CLI subcommands parse.

use std::process::Command;

#[test]
fn binary_runs_and_reports_version() {
    let output = Command::new(env!("CARGO_BIN_EXE_configuratorlinux"))
        .arg("--version")
        .output()
        .expect("binary should run");

    assert!(
        output.status.success(),
        "--version exited non-zero: {:?}",
        output
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("configuratorlinux"),
        "version output should mention the binary name, got: {stdout}"
    );
}

#[test]
fn binary_runs_help() {
    let output = Command::new(env!("CARGO_BIN_EXE_configuratorlinux"))
        .arg("--help")
        .output()
        .expect("binary should run");

    assert!(
        output.status.success(),
        "--help exited non-zero: {:?}",
        output
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("USAGE"), "help should mention USAGE");
}

/// `device list` must say *why* usbmuxd could not be used.
///
/// The v0.1.0 behaviour was to fold every enumeration error into an empty
/// list, so this command printed "(no devices connected — start usbmuxd and
/// plug in an iOS device)" and exited 4 whether usbmuxd was missing, running
/// with nothing attached, or running but not openable by this user. Three
/// problems, one message, and it pointed at the wrong fix for two of them.
///
/// Both cases below are hermetic: `USBMUXD_SOCKET_ADDRESS` points the binary
/// at a socket under a temp dir, so no daemon and no device are involved.
#[test]
fn device_list_names_the_transport_reason_it_could_not_use_usbmuxd() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let missing = tmp.path().join("not-usbmuxd.sock");

    let out = Command::new(env!("CARGO_BIN_EXE_configuratorlinux"))
        .args(["device", "list"])
        .env("USBMUXD_SOCKET_ADDRESS", &missing)
        .output()
        .expect("binary should run");
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();

    assert_eq!(
        out.status.code(),
        Some(4),
        "an unreachable usbmuxd exits 4; stderr: {stderr}"
    );
    assert!(
        stderr.contains("usbmuxd is not reachable"),
        "the transport reason must be named, got: {stderr}"
    );
    assert!(
        !stderr.contains("start usbmuxd and plug in an iOS device"),
        "the conflated message is gone; got: {stderr}"
    );
}

/// A socket that exists but is not ours to open is a *permission* problem,
/// not a missing daemon: on a real host usbmuxd is running and the socket is
/// `root:usbmuxd 0660`.
#[cfg(unix)]
#[test]
fn device_list_reports_a_permission_problem_as_one() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let sock = tmp.path().join("usbmuxd.sock");
    // A real socket file, with no permission for this user.
    let _listener = std::os::unix::net::UnixListener::bind(&sock).expect("bind unix socket");
    std::fs::set_permissions(&sock, std::os::unix::fs::PermissionsExt::from_mode(0o000))
        .expect("chmod the socket");

    let out = Command::new(env!("CARGO_BIN_EXE_configuratorlinux"))
        .args(["device", "list"])
        .env("USBMUXD_SOCKET_ADDRESS", &sock)
        .output()
        .expect("binary should run");
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();

    assert_eq!(
        out.status.code(),
        Some(4),
        "a system-service error still exits 4; stderr: {stderr}"
    );
    // Running the suite as root would make the socket readable and turn this
    // into the "not reachable" path, so the assertion names both what must be
    // said and what must not.
    assert!(
        stderr.contains("permission denied on the usbmuxd socket"),
        "EACCES on the socket must be reported as a permission problem, got: {stderr}"
    );
    assert!(
        !stderr.contains("start usbmuxd and plug in an iOS device"),
        "the conflated message is gone; got: {stderr}"
    );
}

/// Regression: `org create` prints "Next: run `configuratorlinux
/// enroll init --org <uuid>`", and the README documents `profile build`
/// without a `--config-dir` flag — but both used to fail with
/// "no config dir (pass --config-dir)" because only `cli::org` and
/// `cli::config` fell back to the XDG-resolved config dir.
///
/// Drives the real binary with an isolated `XDG_CONFIG_HOME` so the
/// fallback is exercised without touching the developer's real store.
#[test]
fn enroll_and_profile_resolve_the_xdg_config_dir_without_a_flag() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin = env!("CARGO_BIN_EXE_configuratorlinux");

    // 1. Create an org in the isolated store.
    let created = Command::new(bin)
        .args(["org", "create", "--name", "Smoke Test Co"])
        .args(["--mdm-url", "https://mdm.example.com/mdm"])
        .env("XDG_CONFIG_HOME", tmp.path())
        .output()
        .expect("binary should run");
    assert!(
        created.status.success(),
        "org create failed: {}",
        String::from_utf8_lossy(&created.stderr)
    );
    let org_id = String::from_utf8_lossy(&created.stdout)
        .split("org ")
        .nth(1)
        .and_then(|s| s.split_whitespace().next())
        .expect("org create should print the new UUID")
        .to_string();

    // 2. `enroll init` must find the store via XDG (no --config-dir).
    let init = Command::new(bin)
        .args(["enroll", "init", "--org", &org_id])
        .env("XDG_CONFIG_HOME", tmp.path())
        .output()
        .expect("binary should run");
    let init_err = String::from_utf8_lossy(&init.stderr);
    assert!(
        init.status.success(),
        "enroll init should resolve the XDG config dir; stderr: {init_err}"
    );
    assert!(
        !init_err.contains("no config dir"),
        "enroll init still requires --config-dir: {init_err}"
    );

    // 3. `profile build` likewise.
    let out = tmp.path().join("smoke.mobileconfig");
    let build = Command::new(bin)
        .args(["profile", "build", &org_id, "--out"])
        .arg(&out)
        .env("XDG_CONFIG_HOME", tmp.path())
        .output()
        .expect("binary should run");
    let build_err = String::from_utf8_lossy(&build.stderr);
    assert!(
        build.status.success(),
        "profile build should resolve the XDG config dir; stderr: {build_err}"
    );
    assert!(
        out.exists(),
        "profile build should write {}; stderr: {build_err}",
        out.display()
    );
}

/// `config capabilities` must probe the same usbmuxd every other command
/// uses: `$USBMUXD_SOCKET_ADDRESS` when set, the platform default otherwise.
///
/// It used to open `/var/run/usbmuxd` directly, so a virtual-bench session
/// (which points the env var at its simulated daemon) was told the daemon was
/// unreachable while `device list` worked against it. The probe also did not
/// compile on Windows, where the usbmuxd transport is TCP.
#[cfg(unix)]
#[test]
fn config_capabilities_probes_the_usbmuxd_it_was_pointed_at() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let sock = tmp.path().join("usbmuxd.sock");
    // A listener is enough: the probe connects and drops.
    let _listener = std::os::unix::net::UnixListener::bind(&sock).expect("bind unix socket");

    let out = Command::new(env!("CARGO_BIN_EXE_configuratorlinux"))
        .args(["config", "capabilities"])
        .env("USBMUXD_SOCKET_ADDRESS", &sock)
        .env("XDG_CONFIG_HOME", tmp.path())
        .output()
        .expect("binary should run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "a reachable daemon exits 0; stdout: {stdout}, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains("usbmuxd        reachable"),
        "the probe must honour USBMUXD_SOCKET_ADDRESS, got: {stdout}"
    );

    // And the negative case still reports unreachable with exit 4.
    let missing = tmp.path().join("gone.sock");
    let out = Command::new(env!("CARGO_BIN_EXE_configuratorlinux"))
        .args(["config", "capabilities"])
        .env("USBMUXD_SOCKET_ADDRESS", &missing)
        .env("XDG_CONFIG_HOME", tmp.path())
        .output()
        .expect("binary should run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(4));
    assert!(
        stdout.contains("usbmuxd        unreachable"),
        "a missing socket reports unreachable, got: {stdout}"
    );
}

/// `config log` reads a real log: every run appends an invocation line to
/// `<config_dir>/logs/configuratorlinux.log`.
///
/// The command existed but nothing wrote the file it reads, so it always
/// answered "(no logs yet)".
#[test]
fn config_log_reads_what_previous_runs_wrote() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bin = env!("CARGO_BIN_EXE_configuratorlinux");
    let dir = tmp.path().to_string_lossy().to_string();

    let first = Command::new(bin)
        .args(["--config-dir", &dir, "config", "where"])
        .output()
        .expect("binary should run");
    assert!(first.status.success());
    // A plain run stays quiet on stderr; the log is the record.
    assert!(
        first.stderr.is_empty(),
        "a default run should not log to the console, got: {}",
        String::from_utf8_lossy(&first.stderr)
    );

    let out = Command::new(bin)
        .args(["--config-dir", &dir, "config", "log", "--tail", "20"])
        .output()
        .expect("binary should run");
    let log = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "config log failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        log.contains("config where"),
        "the earlier invocation must be in the log, got: {log}"
    );
}

/// Log lines must never land in stdout: `--json` output is parsed by scripts,
/// and tracing's default writer is stdout.
#[test]
fn verbose_json_stays_parseable() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path().to_string_lossy().to_string();
    let out = Command::new(env!("CARGO_BIN_EXE_configuratorlinux"))
        .args(["-v", "--config-dir", &dir, "--json", "org", "list"])
        .output()
        .expect("binary should run");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("-v must not corrupt JSON stdout ({e}): {stdout}"));
    assert!(parsed.as_array().is_some_and(|a| a.is_empty()));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("INFO"),
        "with -v the human log belongs on stderr, where it cannot corrupt stdout"
    );
}
