use std::{
    fmt::Write,
    io::Read,
    os::unix::{
        net::{UnixListener, UnixStream},
        process::CommandExt as _,
    },
    path::{self, PathBuf},
    process::{Command, Stdio},
    time,
};

use anyhow::{anyhow, Context};
use nix::{
    sys::signal::{self, Signal},
    unistd::{ForkResult, Pid},
};
use ntest::timeout;
use regex::Regex;

mod support;

use crate::support::{
    daemon::{AttachArgs, DaemonArgs},
    tmpdir,
};

#[test]
#[timeout(30000)]
fn start() -> anyhow::Result<()> {
    let tmp_dir = tmpdir::Dir::new("/tmp/shpool-test")?;

    let mut child = Command::new(support::shpool_bin()?)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .arg("--socket")
        .arg(tmp_dir.path().join("shpool.socket"))
        .arg("daemon")
        .spawn()
        .context("spawning daemon process")?;

    // The server should start up and run without incident for
    // half a second.
    std::thread::sleep(time::Duration::from_millis(500));

    child.kill().context("killing child")?;

    let mut stdout = child.stdout.take().context("missing stdout")?;
    let mut stdout_str = String::from("");
    stdout.read_to_string(&mut stdout_str).context("slurping stdout")?;

    if !stdout_str.is_empty() {
        println!("{stdout_str}");
        return Err(anyhow!("unexpected stdout output"));
    }

    let mut stderr = child.stderr.take().context("missing stderr")?;
    let mut stderr_str = String::from("");
    stderr.read_to_string(&mut stderr_str).context("slurping stderr")?;
    assert!(stderr_str.contains("STARTING DAEMON"));

    Ok(())
}

// Regression test: the daemon must create the socket's parent directory
// if it does not exist yet (fresh installs have no
// $XDG_RUNTIME_DIR/shpool dir, and autodaemonize-on-first-attach used
// to fail outright there).
#[test]
#[timeout(30000)]
fn start_with_missing_socket_dir() -> anyhow::Result<()> {
    let tmp_dir = tmpdir::Dir::new("/tmp/shpool-test")?;
    let socket_path = tmp_dir.path().join("missing").join("sub").join("shpool.socket");

    let mut child = Command::new(support::shpool_bin()?)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .arg("--socket")
        .arg(&socket_path)
        .arg("daemon")
        .spawn()
        .context("spawning daemon process")?;

    // spin until we can dial the socket successfully
    let mut connected = false;
    let mut sleep_dur = time::Duration::from_millis(5);
    for _ in 0..12 {
        if UnixStream::connect(&socket_path).is_ok() {
            connected = true;
            break;
        }
        std::thread::sleep(sleep_dur);
        sleep_dur *= 2;
    }

    child.kill().context("killing daemon")?;
    child.wait().context("reaping daemon")?;
    assert!(connected, "daemon never bound its socket under a missing parent dir");

    Ok(())
}

#[test]
#[timeout(30000)]
#[cfg_attr(target_os = "macos", ignore)] // systemd activation is a linux only feature
fn systemd_activation() -> anyhow::Result<()> {
    let tmp_dir = tmpdir::Dir::new("/tmp/shpool-test")?;
    let sock_path = tmp_dir.path().join("shpool.socket");
    let activation_sock = UnixListener::bind(&sock_path)?;

    let (parent_stderr, child_stderr) =
        nix::unistd::pipe().context("creating pipe to collect stderr")?;
    let child_stderr_pipe = Stdio::from(child_stderr);
    let mut cmd = Command::new(support::shpool_bin()?);
    cmd.stdout(Stdio::piped())
        .stderr(child_stderr_pipe)
        .env("LISTEN_FDS", "1")
        .env("LISTEN_FDNAMES", sock_path)
        .arg("daemon");

    let mut pid_buf = String::with_capacity(128);

    // We use fork both so we can correctly set LISTEN_PID and so
    // that the daemon will inherit the socket fd the way that we
    // want.
    //
    // We have to manually fork rather than using pre_exec because
    // there does not appear to be a way to set an environment
    // variable the child will inherit in the pre_exec callback.
    //
    // Safety: it's a test, get off my back. I try to avoid allocating.
    let child_pid = match unsafe { nix::unistd::fork() } {
        Ok(ForkResult::Parent { child, .. }) => child,
        Ok(ForkResult::Child) => {
            // place the unix socket file descriptor in the right place
            // Safety: We are sure that FD 3 is not open, and the returned OwnedFd will be
            // its only owner.
            let fdarg = match unsafe { nix::unistd::dup2_raw(&activation_sock, 3) } {
                Ok(newfd) => newfd,
                Err(e) => {
                    eprintln!("dup err: {e}");
                    std::process::exit(1)
                }
            };

            // unset the fd_cloexec flag on the file descriptor so
            // we can actually pass it down to the child
            let fdflags = nix::fcntl::fcntl(&fdarg, nix::fcntl::FcntlArg::F_GETFD)
                .expect("getfd flags to work");
            let mut newflags = nix::fcntl::FdFlag::from_bits(fdflags).unwrap();
            newflags.remove(nix::fcntl::FdFlag::FD_CLOEXEC);
            nix::fcntl::fcntl(&fdarg, nix::fcntl::FcntlArg::F_SETFD(newflags))
                .expect("FD_CLOEXEC to be unset");

            // set the LISTEN_PID environment variable without
            // allocating
            write!(&mut pid_buf, "{}", std::process::id()).expect("to be able to format the pid");
            cmd.env("LISTEN_PID", pid_buf);

            let err = cmd.exec();
            eprintln!("exec err: {err:?}");
            std::process::exit(1);
        }
        Err(e) => {
            return Err(e).context("forking daemon proc");
        }
    };

    // The server should start up and run without incident for
    // half a second.
    std::thread::sleep(time::Duration::from_millis(500));

    // kill the daemon proc and reap the return code
    nix::sys::signal::kill(child_pid, Some(nix::sys::signal::Signal::SIGKILL))
        .context("killing daemon")?;
    nix::sys::wait::waitpid(child_pid, None).context("reaping daemon")?;

    let mut stderr_buf: Vec<u8> = vec![0; 1024 * 8];
    let len = nix::unistd::read(&parent_stderr, &mut stderr_buf[..]).context("reading stderr")?;
    let stderr = String::from_utf8_lossy(&stderr_buf[..len]);
    assert!(stderr.contains("using systemd activation socket"));

    Ok(())
}

#[test]
#[timeout(30000)]
fn config() -> anyhow::Result<()> {
    let tmp_dir = tmpdir::Dir::new("/tmp/shpool-test")?;

    let mut child = Command::new(support::shpool_bin()?)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .arg("--socket")
        .arg(tmp_dir.path().join("shpool.socket"))
        .arg("--config-file")
        .arg(support::testdata_file("empty.toml"))
        .arg("daemon")
        .spawn()
        .context("spawning daemon process")?;

    // The server should start up and run without incident for
    // half a second.
    std::thread::sleep(time::Duration::from_millis(500));

    child.kill().context("killing child")?;

    let mut stdout = child.stdout.take().context("missing stdout")?;
    let mut stdout_str = String::from("");
    stdout.read_to_string(&mut stdout_str).context("slurping stdout")?;

    if !stdout_str.is_empty() {
        println!("{stdout_str}");
        return Err(anyhow!("unexpected stdout output"));
    }

    let mut stderr = child.stderr.take().context("missing stderr")?;
    let mut stderr_str = String::from("");
    stderr.read_to_string(&mut stderr_str).context("slurping stderr")?;
    assert!(stderr_str.contains("STARTING DAEMON"));

    Ok(())
}

// Regression test: an autodaemonized daemon must still hot-reload its
// config. The daemonizing fork used to happen after the config manager
// had already spawned its watcher threads, and threads do not survive
// fork, so config edits were silently ignored until a daemon restart.
#[test]
#[timeout(30000)]
fn autodaemonized_daemon_reloads_config() -> anyhow::Result<()> {
    let tmp_dir = tmpdir::Dir::new("/tmp/shpool-test")?;
    let socket_path = tmp_dir.path().join("shpool.socket");
    let config_path = tmp_dir.path().join("config.toml");
    std::fs::copy(support::testdata_file("norc.toml"), &config_path)?;

    // autodaemonize by running an attach
    let out = Command::new(support::shpool_bin()?)
        .arg("--daemonize")
        .arg("--socket")
        .arg(&socket_path)
        .arg("--config-file")
        .arg(&config_path)
        .arg("attach")
        .arg("-c")
        .arg("true")
        .arg("boot")
        .output()
        .context("autodaemonizing")?;
    assert!(
        out.status.success(),
        "bootstrap attach failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // edit the config; the daemonized daemon should pick the change up
    // and log the reloaded value
    let config = std::fs::read_to_string(&config_path)?;
    let config = config.replace("prompt_prefix = \"\"", "prompt_prefix = \"RELOADMARKER\"");
    assert!(config.contains("RELOADMARKER"), "fixture changed, test needs updating");
    std::fs::write(&config_path, &config)?;

    let log_path = socket_path.with_file_name("daemonized-shpool.log");
    let reloaded = support::wait_until(|| {
        let log = std::fs::read_to_string(&log_path).unwrap_or_default();
        Ok(log.contains("RELOADMARKER"))
    });

    // clean up the background daemon before asserting
    let pid_file = socket_path.with_file_name("daemonized-shpool.pid");
    if let Ok(pid_str) = std::fs::read_to_string(&pid_file) {
        if let Ok(pid) = pid_str.trim().parse::<i32>() {
            let _ = signal::kill(Pid::from_raw(pid), Signal::SIGKILL);
        }
    }

    reloaded.context("the autodaemonized daemon never reloaded its config")?;
    Ok(())
}

#[test]
#[timeout(30000)]
fn hooks() -> anyhow::Result<()> {
    let mut daemon_proc =
        support::daemon::Proc::new_instrumented("norc.toml").context("starting daemon proc")?;
    let sh1_detached_re = Regex::new("sh1.*disconnected")?;

    {
        // 1 new session
        let mut sh1_proc = daemon_proc
            .attach(
                "sh1",
                AttachArgs { cmd: Some(String::from("/bin/bash")), ..Default::default() },
            )
            .context("starting attach proc")?;

        // sequencing
        let mut sh1_matcher = sh1_proc.line_matcher()?;
        sh1_proc.run_cmd("echo hi")?;
        sh1_matcher.scan_until_re("hi$")?;

        // 1 busy
        let mut busy_proc = daemon_proc
            .attach(
                "sh1",
                AttachArgs { cmd: Some(String::from("/bin/bash")), ..Default::default() },
            )
            .context("starting attach proc")?;
        busy_proc.proc.wait()?;
    } // 1 client disconnect

    // spin until sh1 disconnects
    daemon_proc.wait_until_list_matches(|listout| sh1_detached_re.is_match(listout))?;

    // 1 reattach
    let mut sh1_proc = daemon_proc
        .attach("sh1", AttachArgs { cmd: Some(String::from("/bin/bash")), ..Default::default() })
        .context("starting attach proc")?;
    sh1_proc.run_cmd("exit")?; // 1 shell disconnect

    support::wait_until(|| {
        let hook_records = daemon_proc.hook_records.as_ref().unwrap().lock();
        Ok(!hook_records.shell_disconnects.is_empty())
    })?;

    let hook_records = daemon_proc.hook_records.as_ref().unwrap().lock();
    eprintln!("hook_records: {hook_records:?}");
    assert_eq!(hook_records.new_sessions[0], "sh1");
    assert_eq!(hook_records.reattaches[0], "sh1");
    assert_eq!(hook_records.busys[0], "sh1");
    assert_eq!(hook_records.client_disconnects[0], "sh1");
    assert_eq!(hook_records.shell_disconnects[0], "sh1");

    Ok(())
}

#[test]
#[timeout(30000)]
fn cleanup_socket() -> anyhow::Result<()> {
    let mut daemon_proc = support::daemon::Proc::new(
        "norc.toml",
        DaemonArgs { listen_events: false, ..DaemonArgs::default() },
    )
    .context("starting daemon proc")?;

    signal::kill(Pid::from_raw(daemon_proc.proc.as_ref().unwrap().id() as i32), Signal::SIGINT)?;

    daemon_proc.proc_wait()?;

    assert!(!path::Path::new(&daemon_proc.socket_path).exists());
    assert!(!daemon_proc.events_socket_path().exists());
    Ok(())
}

#[test]
#[timeout(30000)]
fn stale_socket_autodaemonize() -> anyhow::Result<()> {
    let tmp_dir = tmpdir::Dir::new("/tmp/shpool-test")?;
    let socket_path = tmp_dir.path().join("shpool.socket");

    // Create a stale socket: UnixListener::drop() closes the fd but does NOT
    // remove the socket file on Linux/macOS, leaving a dead file on disk.
    {
        let _listener = UnixListener::bind(&socket_path).context("binding stale socket")?;
    }
    assert!(socket_path.exists(), "stale socket file should persist after listener drop");
    assert!(
        matches!(
            UnixStream::connect(&socket_path).map_err(|e| e.kind()),
            Err(std::io::ErrorKind::ConnectionRefused)
        ),
        "expected ConnectionRefused on stale socket"
    );

    // shpool list --daemonize should succeed despite the stale socket file.
    // Without the fix this times out with "control socket never came up".
    let log_file = tmp_dir.path().join("shpool.log");
    let out = Command::new(support::shpool_bin()?)
        .arg("--daemonize")
        .arg("--socket")
        .arg(&socket_path)
        .arg("--log-file")
        .arg(&log_file)
        .arg("--config-file")
        .arg(support::testdata_file("norc.toml"))
        .arg("list")
        .output()
        .context("running shpool list --daemonize")?;

    // Best-effort cleanup of the background daemon spawned by --daemonize.
    Command::new("pkill").arg("-f").arg(socket_path.to_string_lossy().as_ref()).output().ok();

    assert!(out.status.success(), "shpool list should succeed despite stale socket");
    Ok(())
}

#[test]
#[timeout(30000)]
fn echo_sentinel() -> anyhow::Result<()> {
    let output = Command::new(support::shpool_bin()?)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("SHPOOL__INTERNAL__PRINT_SENTINEL", "prompt")
        .arg("daemon")
        .output()?;

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("SHPOOL_PROMPT_SETUP_SENTINEL"));

    Ok(())
}

// Regression test: events subscribers that disconnect while no events
// are flowing must be reaped promptly. The sink used to only poll
// subscribers with pending bytes, so idle disconnected subscribers
// held daemon fds until the next event happened to be published.
#[test]
#[timeout(30000)]
fn idle_events_subscribers_reaped() -> anyhow::Result<()> {
    let daemon_proc = support::daemon::Proc::new(
        "norc.toml",
        DaemonArgs { listen_events: false, ..DaemonArgs::default() },
    )
    .context("starting daemon proc")?;
    let pid = daemon_proc.proc.as_ref().unwrap().id();

    let count_fds = |pid: u32| -> anyhow::Result<usize> {
        let out =
            Command::new("lsof").arg("-p").arg(pid.to_string()).output().context("running lsof")?;
        Ok(String::from_utf8_lossy(&out.stdout).lines().count())
    };

    let events_socket = daemon_proc.events_socket_path();
    let baseline = count_fds(pid)?;

    // connect a batch of subscribers and make sure the daemon took them
    let conns: Vec<UnixStream> =
        (0..20).map(|_| UnixStream::connect(&events_socket)).collect::<Result<_, _>>()?;
    support::wait_until(|| Ok(count_fds(pid)? >= baseline + 20))
        .context("daemon never accepted the subscribers")?;

    // disconnect them all; with no events flowing, the daemon must still
    // notice and release their fds
    drop(conns);
    support::wait_until(|| Ok(count_fds(pid)? <= baseline + 2))
        .context("daemon held on to disconnected idle subscribers")?;

    Ok(())
}

#[test]
#[timeout(30000)]
fn allows_dynamic_log_adjustments() -> anyhow::Result<()> {
    let mut daemon_proc =
        support::daemon::Proc::new("norc.toml", DaemonArgs { verbosity: 0, ..Default::default() })
            .context("starting daemon proc")?;

    daemon_proc.set_log_level("trace")?;

    // Loop because the data might not get flushed the first time through.
    loop {
        let mut sh1 = daemon_proc.attach("sh1", AttachArgs::default())?;
        // let mut line_matcher1 = sh1.line_matcher()?;
        sh1.run_cmd("echo hi")?;
        // line_matcher1.scan_until_re("hi$")?;

        // Make sure trace level data landed in the log despite the fact
        // that we started the daemon with a verbosity level of 0.
        let log_data = std::fs::read_to_string(&daemon_proc.log_file)?;
        if log_data.contains("echo hi") {
            break;
        }

        std::thread::sleep(time::Duration::from_millis(300));
    }

    Ok(())
}

#[test]
#[timeout(30000)]
fn autodaemonize() -> anyhow::Result<()> {
    let tmp_dir = tmpdir::Dir::new("/tmp/shpool-test")?;
    eprintln!("testing autodaemonization in {:?}", tmp_dir.path());

    let mut socket_path = PathBuf::from(tmp_dir.path());
    socket_path.push("control.sock");

    let mut log_file = PathBuf::from(tmp_dir.path());
    log_file.push("attach.log");

    // we have to manually spawn the child because the whole point is that there
    // isn't a daemon yet so we can't use the attach method.
    let mut child = Command::new(support::shpool_bin()?)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .arg("--daemonize")
        .arg("--socket")
        .arg(socket_path)
        .arg("--log-file")
        .arg(log_file)
        .arg("--config-file")
        .arg(support::testdata_file("norc.toml"))
        .arg("attach")
        .arg("sh1")
        .spawn()
        .context("spawning attach process")?;

    // After half a second, the daemon should have spanwed
    std::thread::sleep(time::Duration::from_millis(500));
    child.kill().context("killing child")?;

    let mut stdout = child.stdout.take().context("missing stdout")?;
    let mut stdout_str = String::from("");
    stdout.read_to_string(&mut stdout_str).context("slurping stdout")?;
    let stdout_re = Regex::new(".*prompt>.*")?;
    assert!(stdout_re.is_match(&stdout_str));

    // best effort attempt to clean up after ourselves
    Command::new("pkill")
        .arg("-f")
        .arg("shpool-test-autodaemonize")
        .output()
        .context("running cleanup process")?;

    Ok(())
}

#[test]
#[timeout(30000)]
fn daemonize_cwd_cleanup() -> anyhow::Result<()> {
    let launch_dir = tmpdir::Dir::new("/tmp/shpool-test-launch")?;
    let daemon_dir = tmpdir::Dir::new("/tmp/shpool-test-daemon")?;

    let socket_path = daemon_dir.path().join("shpool.socket");
    let log_file = daemon_dir.path().join("shpool.log");

    // Launch from launch_dir
    let out = Command::new(support::shpool_bin()?)
        .current_dir(launch_dir.path())
        .arg("--daemonize")
        .arg("--socket")
        .arg(&socket_path)
        .arg("--log-file")
        .arg(&log_file)
        .arg("--config-file")
        .arg(support::testdata_file("norc.toml"))
        .arg("list")
        .output()
        .context("running shpool list --daemonize")?;

    assert!(out.status.success(), "shpool list should succeed");

    // Give it a moment just in case
    std::thread::sleep(time::Duration::from_millis(100));

    // Explicitly try to remove the launch directory.
    // If the daemon didn't cd /, this might fail because the directory is busy.
    let rm_res = std::fs::remove_dir_all(launch_dir.path());

    // Best-effort cleanup of the background daemon spawned by --daemonize.
    Command::new("pkill").arg("-f").arg(socket_path.to_string_lossy().as_ref()).output().ok();

    rm_res.context("removing launch directory")?;

    Ok(())
}

#[test]
#[timeout(30000)]
fn daemonize_pid_file_exists() -> anyhow::Result<()> {
    let tmp_dir = tmpdir::Dir::new("/tmp/shpool-test-pid")?;
    let socket_path = tmp_dir.path().join("shpool.socket");
    let log_file = tmp_dir.path().join("shpool.log");
    let pid_file = tmp_dir.path().join("daemonized-shpool.pid");

    // Launch daemon via autodaemonize
    let out = Command::new(support::shpool_bin()?)
        .arg("--daemonize")
        .arg("--socket")
        .arg(&socket_path)
        .arg("--log-file")
        .arg(&log_file)
        .arg("--config-file")
        .arg(support::testdata_file("norc.toml"))
        .arg("list")
        .output()
        .context("running shpool list --daemonize")?;

    assert!(out.status.success(), "shpool list should succeed");

    // Give it a moment to spawn
    std::thread::sleep(time::Duration::from_millis(500));

    let pid_exists = pid_file.exists();

    // Cleanup
    Command::new("pkill").arg("-f").arg(socket_path.to_string_lossy().as_ref()).output().ok();

    assert!(pid_exists, "pid file should exist while daemon is running");

    Ok(())
}
