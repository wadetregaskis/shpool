use std::{fs, io::Write, process::Command, sync::mpsc, time::Duration};

use anyhow::Context;
use ntest::timeout;

mod support;

use crate::support::{daemon::DaemonArgs, tmpdir};

/// Regression test for a deadlock where the global `shells` mutex is held
/// during `spawn_subshell` -> `wait_for_startup`. If `wait_for_startup`
/// blocks (e.g. the shell never produces the startup sentinel), the mutex
/// is held forever, blocking ALL daemon operations (list, attach, detach,
/// kill) that need it.
///
/// This test:
/// 1. Creates a "shell" that just sleeps (never produces the sentinel)
/// 2. Uses a config with non-empty prompt_prefix (triggers sentinel injection)
/// 3. Spawns an attach (which hangs in wait_for_startup, holding the mutex)
/// 4. Tries `list` — on buggy code this deadlocks; on fixed code it returns
#[test]
#[timeout(20000)]
fn list_not_blocked_by_slow_shell_spawn() -> anyhow::Result<()> {
    let tmp_dir = tmpdir::Dir::new("/tmp/shpool-test")?;

    let config_tmpl = fs::read_to_string(support::testdata_file("custom_shell.toml.tmpl"))?;
    let config_contents = config_tmpl
        .replace("SHELL", support::testdata_file("hang_shell.sh").to_string_lossy().as_ref());
    let config_file = tmp_dir.path().join("custom_shell.toml");
    {
        let mut f = fs::File::create(&config_file)?;
        f.write_all(config_contents.as_bytes())?;
    }

    let mut daemon_proc = support::daemon::Proc::new(&config_file, DaemonArgs::default())
        .context("starting daemon proc")?;

    let _attach_proc =
        daemon_proc.attach("sh1", Default::default()).context("starting attach proc")?;
    // not really needed, just here to test the events system
    daemon_proc.await_event("wait-for-startup-enter")?;

    // Now try `list` in a background thread with a timeout.
    // On BUGGY code: list blocks forever (deadlock on shells mutex).
    // On FIXED code: list returns immediately.
    let (tx, rx) = mpsc::channel();
    let socket_for_list = daemon_proc.socket_path.clone();
    let shpool_bin = support::shpool_bin()?;
    std::thread::spawn(move || {
        let result = Command::new(&shpool_bin)
            .arg("-vv")
            .arg("--socket")
            .arg(&socket_for_list)
            .arg("--no-daemonize")
            .arg("list")
            .output();
        let _ = tx.send(result);
    });

    // Wait for list to complete, with a 5-second timeout.
    let list_result = rx.recv_timeout(Duration::from_secs(5));

    match list_result {
        Ok(Ok(output)) => {
            assert!(
                output.status.success(),
                "list should succeed, stderr: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(stdout.contains("NAME"), "list output should contain headers");
            Ok(())
        }
        Ok(Err(e)) => {
            panic!("list command failed to execute: {:?}", e);
        }
        Err(_) => {
            panic!(
                "DEADLOCK DETECTED: `shpool list` did not complete within 5 seconds. \
                 The shells mutex is being held by spawn_subshell/wait_for_startup, \
                 blocking all other daemon operations."
            );
        }
    }
}

/// Regression test for a race where the bidi-stream unwind in handle_attach
/// removes a same-named *replacement* session from the session table.
///
/// Sequence: a session's shell is killed (e.g. `shpool kill`), which removes
/// the table entry, but the old handle_attach thread is still tearing down.
/// A new same-named session is created and inserted. The old thread then
/// finishes its teardown and blindly does `shells.remove(name)`, clobbering
/// the replacement session's entry. The replacement shell keeps running but
/// is no longer listed and can never be reattached.
#[test]
#[timeout(30000)]
fn kill_then_quick_reattach_does_not_orphan_replacement() -> anyhow::Result<()> {
    let mut daemon_proc = support::daemon::Proc::new("norc.toml", DaemonArgs::default())
        .context("starting daemon proc")?;

    // session 1: attach and wait for it to be streaming
    let _attach_proc =
        daemon_proc.attach("sh1", Default::default()).context("starting attach proc")?;
    daemon_proc.await_event("daemon-bidi-stream-enter")?;

    // pause the old handle_attach thread right after its bidi stream ends,
    // before it runs its session table cleanup
    daemon_proc.send_event_command("pause-at daemon-bidi-stream-done")?;

    // kill the session; handle_kill removes the table entry immediately,
    // and the old handle_attach thread starts tearing down and hits the pause
    let kill_out = daemon_proc.kill(vec![String::from("sh1")])?;
    assert!(kill_out.status.success(), "kill failed");
    daemon_proc.await_event("paused-at daemon-bidi-stream-done")?;

    // create a replacement session with the same name while the old
    // handle_attach thread is still paused mid-teardown
    let mut attach_proc2 =
        daemon_proc.attach("sh1", Default::default()).context("starting second attach proc")?;
    let mut line_matcher2 = attach_proc2.line_matcher()?;
    attach_proc2.run_cmd("echo hi2")?;
    line_matcher2.scan_until_re("hi2$")?;

    // let the old handle_attach thread finish its teardown
    daemon_proc.send_event_command("release daemon-bidi-stream-done")?;
    std::thread::sleep(Duration::from_millis(500));

    // the replacement session must still be registered
    let list_out = daemon_proc.list()?;
    assert!(
        String::from_utf8_lossy(list_out.stdout.as_slice()).contains("sh1"),
        "the replacement session was clobbered by the old session's teardown"
    );

    Ok(())
}

/// Regression test for a bug where shpool would loop forever if the shell
/// exited immediately during startup while we were waiting for the
/// startup sentinel.
#[test]
#[timeout(10000)]
fn no_loop_on_shell_exit_during_startup() -> anyhow::Result<()> {
    let tmp_dir = tmpdir::Dir::new("/tmp/shpool-test")?;

    let config_tmpl = fs::read_to_string(support::testdata_file("custom_shell.toml.tmpl"))?;
    // Use /bin/true as the shell so it exits immediately.
    // We need to trigger wait_for_startup, which happens when prompt_prefix is set.
    let config_contents = config_tmpl.replace("SHELL", "/bin/true");
    let config_file = tmp_dir.path().join("exit_shell.toml");
    {
        let mut f = fs::File::create(&config_file)?;
        f.write_all(config_contents.as_bytes())?;
    }

    let mut daemon_proc = support::daemon::Proc::new(&config_file, DaemonArgs::default())
        .context("starting daemon proc")?;

    // Try to attach. This should trigger wait_for_startup because prompt_prefix is
    // set in hang_shell.toml.tmpl.
    // The shell (/bin/true) will exit immediately, causing wait_for_startup to get
    // EOF. On BUGGY code: this loops forever in the daemon.
    // On FIXED code: this returns an error in the daemon, and the attach proc
    // finishes.
    let mut attach_proc =
        daemon_proc.attach("sh1", Default::default()).context("starting attach proc")?;

    // Wait for the attach process to exit.
    let _status = attach_proc.proc.wait().context("waiting for attach proc")?;

    Ok(())
}

/// Regression test for a daemon-wide deadlock in handle_detach.
///
/// handle_detach used untimed rendezvous channel ops while holding the
/// global shells lock. If a session's shell->client thread is wedged
/// (e.g. blocked writing to a client that stopped draining its socket),
/// `shpool detach` would block forever inside the global lock, hanging
/// every other daemon operation (list, attach, kill) — including the
/// `shpool attach -f` a user would reach for to recover.
#[test]
#[timeout(30000)]
fn detach_of_wedged_session_does_not_freeze_daemon() -> anyhow::Result<()> {
    let mut daemon_proc = support::daemon::Proc::new("norc.toml", DaemonArgs::default())
        .context("starting daemon proc")?;

    let mut attach_proc =
        daemon_proc.attach("wedge", Default::default()).context("starting attach proc")?;
    let mut lm = attach_proc.line_matcher()?;
    attach_proc.run_cmd("echo ready")?;
    lm.scan_until_re("ready$")?;

    // Generate a flood of output, and stop the client once the output is
    // flowing so it stops draining its socket; the daemon's shell->client
    // thread ends up blocked in a write to the full socket.
    attach_proc.run_cmd("seq 1 200000")?;
    lm.scan_until_re("^3$")?;
    let attach_pid = nix::unistd::Pid::from_raw(attach_proc.proc.id() as i32);
    nix::sys::signal::kill(attach_pid, nix::sys::signal::Signal::SIGSTOP)
        .context("stopping attach client")?;
    std::thread::sleep(Duration::from_millis(1500));

    // Ask the daemon to detach the wedged session; on buggy code this
    // request blocks forever while holding the global session table lock.
    let socket_for_detach = daemon_proc.socket_path.clone();
    let shpool_bin = support::shpool_bin()?;
    let detach_bin = shpool_bin.clone();
    std::thread::spawn(move || {
        let _ = Command::new(&detach_bin)
            .arg("--socket")
            .arg(&socket_for_detach)
            .arg("--no-daemonize")
            .arg("detach")
            .arg("wedge")
            .output();
    });
    std::thread::sleep(Duration::from_millis(500));

    // The daemon must still be able to service other requests.
    let (tx, rx) = mpsc::channel();
    let socket_for_list = daemon_proc.socket_path.clone();
    std::thread::spawn(move || {
        let result = Command::new(&shpool_bin)
            .arg("--socket")
            .arg(&socket_for_list)
            .arg("--no-daemonize")
            .arg("list")
            .output();
        let _ = tx.send(result);
    });
    let list_result = rx.recv_timeout(Duration::from_secs(5));

    // resume the stopped client so everything can tear down cleanly
    let _ = nix::sys::signal::kill(attach_pid, nix::sys::signal::Signal::SIGCONT);

    match list_result {
        Ok(Ok(output)) => {
            assert!(
                output.status.success(),
                "list failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            Ok(())
        }
        Ok(Err(e)) => panic!("list command failed to execute: {e:?}"),
        Err(_) => panic!(
            "DEADLOCK: `shpool list` hung for 5 seconds; handle_detach is \
             blocking the daemon while holding the global shells lock"
        ),
    }
}

/// Regression test for a bug where shpool would fail to spawn new shells
/// if the binary was overwritten (as happens during package updates).
/// When a binary is overwritten, `std::env::current_exe()` returns a path
/// ending in " (deleted)". We need to strip this to correctly self-exec.
#[test]
#[timeout(30000)]
fn replaced_binary_can_still_spawn_shells() -> anyhow::Result<()> {
    let tmp_dir = tmpdir::Dir::new("/tmp/shpool-test")?;
    let bin_dir = tmp_dir.path().join("bin");
    fs::create_dir_all(&bin_dir)?;
    let shpool_bin_orig = support::shpool_bin()?;
    let shpool_bin_path = bin_dir.join("shpool");

    let copy_bin = |src_path: &std::path::Path, dst_path: &std::path::Path| -> anyhow::Result<()> {
        let mut src = fs::File::open(src_path)?;
        let mut dst = fs::File::create(dst_path)?;
        std::io::copy(&mut src, &mut dst)?;
        dst.sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = dst.metadata()?.permissions();
            perms.set_mode(0o755);
            dst.set_permissions(perms)?;
        }
        Ok(())
    };

    copy_bin(&shpool_bin_orig, &shpool_bin_path)?;
    std::thread::sleep(Duration::from_millis(200));

    let config_file = support::testdata_file("prompt_prefix_bash.toml");

    let daemon_args =
        DaemonArgs { bin_path: Some(shpool_bin_path.clone()), ..DaemonArgs::default() };
    let mut daemon_proc =
        support::daemon::Proc::new(&config_file, daemon_args).context("starting daemon proc")?;

    // First attach should work fine.
    let _attach_proc1 =
        daemon_proc.attach("sh1", Default::default()).context("starting first attach proc")?;
    daemon_proc.await_event("wait-for-startup-enter")?;
    // Give it a moment to finish startup
    std::thread::sleep(Duration::from_millis(100));

    // Remove the binary and restore it.
    // This simulates a package update where the old binary is unlinked
    // and a new one is put in its place.
    fs::remove_file(&shpool_bin_path)?;
    copy_bin(&shpool_bin_orig, &shpool_bin_path)?;
    std::thread::sleep(Duration::from_millis(200));

    // Second attach should also work.
    // On BUGGY code: this fails because the daemon tries to exec ".../shpool
    // (deleted) daemon" which does not exist.
    let _attach_proc2 =
        daemon_proc.attach("sh2", Default::default()).context("starting second attach proc")?;
    daemon_proc.await_event("wait-for-startup-enter")?;
    daemon_proc.await_event("daemon-bidi-stream-enter")?;

    Ok(())
}

/// Regression test for an orphaned-ack wedge in the shell->client thread.
///
/// Every ack the shell->client thread sends went over a rendezvous
/// (bounded(0)) channel with an untimed send, while every requester
/// waits with recv_timeout. If a requester ever gave up waiting (e.g.
/// the thread took too long shutting down a slow client during a
/// detach), the thread blocked forever in the abandoned ack send.
/// From then on the session's output was frozen and every reattach
/// failed until the session was killed — matching the long-standing
/// "attach returns immediately with status 1" reports.
#[test]
#[timeout(30000)]
fn orphaned_detach_ack_does_not_wedge_session() -> anyhow::Result<()> {
    let mut daemon_proc = support::daemon::Proc::new("norc.toml", DaemonArgs::default())
        .context("starting daemon proc")?;

    let mut attach_proc =
        daemon_proc.attach("sess", Default::default()).context("starting attach proc")?;
    daemon_proc.await_event("daemon-bidi-stream-enter")?;
    let mut lm = attach_proc.line_matcher()?;
    attach_proc.run_cmd("echo ready")?;
    lm.scan_until_re("ready$")?;

    // Pause the shell->client thread right before it acks the detach so
    // the detach requester times out and abandons the ack.
    daemon_proc.send_event_command("pause-at shell-to-client-pre-disconnect-ack")?;
    let detach_out = daemon_proc.detach(vec![String::from("sess")])?;
    assert!(detach_out.status.success(), "detach failed");
    daemon_proc.await_event("paused-at shell-to-client-pre-disconnect-ack")?;
    daemon_proc.send_event_command("release shell-to-client-pre-disconnect-ack")?;

    // wait for the first attach handler to finish unwinding so the
    // reattach below cannot simply hit a transient Busy
    daemon_proc.await_event("daemon-bidi-stream-done")?;
    std::thread::sleep(Duration::from_millis(100));

    // The session must still accept a fresh client.
    let mut attach_proc2 =
        daemon_proc.attach("sess", Default::default()).context("starting second attach proc")?;
    let mut lm2 = attach_proc2.line_matcher()?;
    attach_proc2.run_cmd("echo alive")?;
    lm2.scan_until_re("alive$")?;

    Ok(())
}

/// Regression test for a spurious detach when a heartbeat ack runs late.
///
/// The heartbeat thread deliberately tolerates send timeouts because the
/// shell->client thread can be busy for a while (the code comments call
/// out minute-long session-restore renders), but it treated a late ACK
/// as a fatal error, tearing down the whole bidi stream and detaching a
/// perfectly healthy client.
#[test]
#[timeout(30000)]
fn slow_heartbeat_ack_does_not_detach_client() -> anyhow::Result<()> {
    let mut daemon_proc = support::daemon::Proc::new("norc.toml", DaemonArgs::default())
        .context("starting daemon proc")?;

    let mut attach_proc =
        daemon_proc.attach("sess", Default::default()).context("starting attach proc")?;
    daemon_proc.await_event("daemon-bidi-stream-enter")?;
    let mut lm = attach_proc.line_matcher()?;
    attach_proc.run_cmd("echo ready")?;
    lm.scan_until_re("ready$")?;

    // Pause the shell->client thread right before it acks a heartbeat,
    // long enough for the heartbeat thread's ack wait to time out.
    daemon_proc.send_event_command("pause-at shell-to-client-pre-heartbeat-ack")?;
    daemon_proc.await_event("paused-at shell-to-client-pre-heartbeat-ack")?;
    std::thread::sleep(Duration::from_millis(600));
    daemon_proc.send_event_command("release shell-to-client-pre-heartbeat-ack")?;

    // let any (buggy) teardown finish
    std::thread::sleep(Duration::from_millis(500));

    // The client must still be attached; a spurious teardown sends it an
    // exit-status chunk that makes it exit.
    assert!(
        attach_proc.proc.try_wait()?.is_none(),
        "the attach client was detached by a slow heartbeat ack"
    );
    attach_proc.run_cmd("echo alive")?;
    lm.scan_until_re("alive$")?;

    Ok(())
}

/// Regression test for an EOF spin loop in the `client_to_shell` thread.
/// If the client abruptly disconnects, the daemon should quickly detect EOF and
/// exit the thread, rather than looping forever and starving other threads
/// (which can cause timeouts).
#[test]
#[timeout(10000)]
fn client_eof_does_not_spin() -> anyhow::Result<()> {
    let mut daemon_proc = support::daemon::Proc::new("norc.toml", DaemonArgs::default())
        .context("starting daemon proc")?;

    let mut attach_proc =
        daemon_proc.attach("sh1", Default::default()).context("starting attach proc")?;

    // wait for attach to finish startup so we know client_to_shell thread is
    // running
    daemon_proc.await_event("daemon-bidi-stream-enter")?;
    std::thread::sleep(Duration::from_millis(100)); // give it a little more time to enter the loop

    // kill the attach proc abruptly. This closes the socket, sending EOF to
    // client_to_shell.
    attach_proc.proc.kill()?;

    // wait for the session to become disconnected
    // On BUGGY code: client_to_shell spins, causing bidi_stream to wait for
    // heartbeat_h which takes >= 500ms (often longer due to CPU starvation).
    // On FIXED code: client_to_shell exits immediately on EOF, bidi_stream detects
    // it within JOIN_POLL_DURATION (50ms).
    daemon_proc.wait_until_list_matches(|out| out.contains("disconnected"))?;

    Ok(())
}

/// Regression test for an EOF spin loop in the pager display thread.
/// If the client abruptly disconnects while viewing the MOTD pager, the daemon
/// should quickly detect EOF and abort the pager display.
#[test]
#[timeout(10000)]
fn pager_eof_does_not_spin() -> anyhow::Result<()> {
    let tmp_dir = tmpdir::Dir::new("/tmp/shpool-test")?;
    let motd_file = tmp_dir.path().join("motd.txt");
    fs::write(&motd_file, "this is a long motd that you must read in a pager\n")?;

    let config_tmpl = fs::read_to_string(support::testdata_file("motd_pager.toml.tmpl"))?;
    let config_contents = config_tmpl.replace("TMP_MOTD_MSG_FILE", motd_file.to_str().unwrap());
    let config_file = tmp_dir.path().join("motd_pager.toml");
    fs::write(&config_file, config_contents)?;

    let mut daemon_proc = support::daemon::Proc::new(&config_file, DaemonArgs::default())
        .context("starting daemon proc")?;

    let mut attach_proc =
        daemon_proc.attach("sh1", Default::default()).context("starting attach proc")?;

    // wait for the attach process to launch the pager
    std::thread::sleep(Duration::from_millis(500));

    // kill the attach proc abruptly. This closes the socket, sending EOF to the
    // pager thread.
    attach_proc.proc.kill()?;

    // Wait for the session to become disconnected.
    // On BUGGY code: the pager thread spins 100% CPU on EOF, and never returns from
    // display(). The session remains "Attached" forever (or until the 10s test
    // timeout). On FIXED code: the pager detects EOF, exits, and the session
    // quickly becomes "Disconnected".
    daemon_proc.wait_until_list_matches(|out| out.contains("disconnected"))?;

    Ok(())
}

/// Regression test: when prompt injection fails (e.g. the shell never
/// prints the startup sentinel before the timeout), the session must
/// not keep gating its output on a prompt sentinel that will never
/// arrive — that used to mute the session's output forever even though
/// the attach "succeeded".
#[test]
#[timeout(30000)]
fn failed_prompt_injection_does_not_mute_session() -> anyhow::Result<()> {
    let tmp_dir = tmpdir::Dir::new("/tmp/shpool-test")?;

    // /bin/cat never prints the startup sentinel, but stays alive and
    // echoes input, standing in for a shell whose startup goes sideways.
    let config_tmpl = fs::read_to_string(support::testdata_file("custom_shell.toml.tmpl"))?;
    let config_contents = config_tmpl.replace("SHELL", "/bin/cat");
    let config_file = tmp_dir.path().join("cat_shell.toml");
    fs::write(&config_file, config_contents)?;

    let mut daemon_proc = support::daemon::Proc::new(
        &config_file,
        DaemonArgs {
            extra_env: vec![(
                String::from("SHPOOL_TEST__STARTUP_SENTINEL_TIMEOUT_MS"),
                String::from("1000"),
            )],
            ..DaemonArgs::default()
        },
    )
    .context("starting daemon proc")?;

    let mut attach_proc =
        daemon_proc.attach("sh1", Default::default()).context("starting attach proc")?;
    let mut lm = attach_proc.line_matcher()?;

    // wait out the (shortened) startup sentinel timeout
    std::thread::sleep(Duration::from_millis(1500));

    // cat echoes our input; the output must reach us
    attach_proc.run_raw("marker123\n".bytes().collect())?;
    lm.scan_until_re("marker123")?;

    Ok(())
}

/// Regression test for a race condition where concurrent attach attempts to
/// a disconnected session can clobber each other's stream, leading to
/// "no client stream" error in the daemon.
#[test]
#[timeout(30000)]
fn concurrent_attach_to_existing_session_race() -> anyhow::Result<()> {
    let mut daemon_proc = support::daemon::Proc::new("norc.toml", DaemonArgs::default())
        .context("starting daemon proc")?;

    let mut attach_first =
        daemon_proc.attach("main", Default::default()).context("starting first attach proc")?;
    daemon_proc.await_event("daemon-bidi-stream-enter")?;

    attach_first.proc.kill()?;
    daemon_proc.wait_until_list_matches(|out| out.contains("disconnected"))?;

    // Pause the daemon before it locks the session to trigger the race.
    daemon_proc.send_event_command("pause-at handle-attach-before-inner-session-lock")?;

    let _attach_a = daemon_proc.attach("main", Default::default()).context("starting attach A")?;
    daemon_proc.await_event("paused-at handle-attach-before-inner-session-lock")?;

    let _attach_b = daemon_proc.attach("main", Default::default()).context("starting attach B")?;
    daemon_proc.await_event("handle-attach-before-select-shell")?;

    // In fixed code, attach b can't finish select shell because of a lock, so
    // we need to use a sleep here to allow it to enter in broken code.
    std::thread::sleep(Duration::from_millis(500));

    daemon_proc.send_event_command("release handle-attach-before-inner-session-lock")?;

    // Disconnect B to trigger the error for A which is using B's stream.
    drop(_attach_b);

    std::thread::sleep(Duration::from_millis(500));

    let log_content = fs::read_to_string(&daemon_proc.log_file)?;

    // On buggy code, the clobbered stream causes a "no client stream" error
    // when the second attach tries to take over after the first exits.
    assert!(
        !log_content.contains("no client stream, should be impossible"),
        "REGRESSION: Daemon logged 'no client stream' error!"
    );

    Ok(())
}

/// Regression test for a bug where shpool would abort the attach process
/// if the MOTD pager exited normally (e.g. less EOF). It should transition
/// to the shell instead.
#[test]
#[timeout(15000)]
fn pager_exit_transitions_to_shell() -> anyhow::Result<()> {
    let tmp_dir = tmpdir::Dir::new("/tmp/shpool-test")?;
    let motd_file = tmp_dir.path().join("motd.txt");
    fs::write(&motd_file, "this is a motd\n")?;

    let config_tmpl = fs::read_to_string(support::testdata_file("motd_pager.toml.tmpl"))?;
    let config_contents = config_tmpl
        .replace("TMP_MOTD_MSG_FILE", motd_file.to_str().unwrap())
        .replace("bin = \"less\"", "bin = \"cat\"");
    let config_file = tmp_dir.path().join("motd_pager.toml");
    fs::write(&config_file, config_contents)?;

    let mut daemon_proc = support::daemon::Proc::new(&config_file, DaemonArgs::default())
        .context("starting daemon proc")?;

    let mut attach_proc =
        daemon_proc.attach("sh1", Default::default()).context("starting attach proc")?;

    daemon_proc.await_event("daemon-bidi-stream-enter")?;

    let mut line_matcher = attach_proc.line_matcher()?;

    // We should be able to run a command in the shell.
    attach_proc.run_cmd("echo 'in-shell'")?;
    line_matcher.scan_until_re("in-shell$")?;

    Ok(())
}
