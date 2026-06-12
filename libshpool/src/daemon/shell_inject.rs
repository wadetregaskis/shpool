// Copyright 2024 Google LLC
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

// This file contains the logic for injecting the `prompt_annotation`
// config option into a user's prompt for known shells.

use std::{
    io::{Read, Write},
    time,
};

use anyhow::{anyhow, Context};
use nix::{poll, poll::PollFlags};
use tracing::{debug, error, info, instrument, warn};

use crate::{
    consts::{SENTINEL_FLAG_VAR, STARTUP_SENTINEL},
    daemon::trie::{Trie, TrieCursor},
    exe, test_hooks,
};

// We don't need an agressive poll cadence because the normal case is
// that we exit the startup sentinal loop after some data comes in and
// we scan the sentinal successfully. We only need to wake up every so
// often to check if we've hit our timeout, which is long.
const SENTINEL_POLL_MS: u16 = 500;

// Even the most sluggish dotfile setup ought to be done within
// 90 seconds.
const SENTINEL_POLL_TIMEOUT: time::Duration = time::Duration::from_secs(90);

#[derive(Debug, Clone)]
enum KnownShell {
    Bash,
    Zsh,
    Fish,
}

/// Inject the given prefix and startup cmdn into the given shell subprocess,
/// using the shell path in `shell` to decide the right way to go about
/// injecting the prefix.
///
/// If either the prefix or startup cmd are blank, we do nothing for that
/// option.
#[instrument(skip_all)]
pub fn maybe_setup(
    pty_master: &mut shpool_pty::fork::Fork,
    prompt_prefix: &str,
    start_cmd: &str,
    session_name: &str,
) -> anyhow::Result<()> {
    let shell_pid = pty_master.child_pid().ok_or(anyhow!("no child pid"))?;
    // scan for the startup sentinel so we know it is safe to sniff the shell
    let mut pty_master = pty_master.is_parent().context("expected parent")?;
    wait_for_startup(&mut pty_master)?;

    let shell_type = sniff_shell(shell_pid);
    debug!("sniffed shell type: {:?}", shell_type);

    // now actually inject the prompt
    let prompt_prefix = resolve_prompt_prefix(prompt_prefix, session_name);

    let mut script = match (prompt_prefix.as_str(), shell_type) {
        (_, Ok(KnownShell::Bash)) => format!(
            r#"
            if [[ -z "${{PROMPT_COMMAND+x}}" ]]; then
               PS1="{prompt_prefix}${{PS1}}"
            else
               SHPOOL__OLD_PROMPT_COMMAND=("${{PROMPT_COMMAND[@]}}")
               SHPOOL__OLD_PS1="${{PS1}}"
               function __shpool__prompt_command() {{
                  PS1="${{SHPOOL__OLD_PS1}}"
                  for prompt_hook in "${{SHPOOL__OLD_PROMPT_COMMAND[@]}}"
                  do
                    eval "${{prompt_hook}}"
                  done
                  PS1="{prompt_prefix}${{PS1}}"
               }}
               PROMPT_COMMAND=__shpool__prompt_command
            fi
        "#
        ),
        (_, Ok(KnownShell::Zsh)) => format!(
            r#"
            typeset -a precmd_functions
            SHPOOL__OLD_PROMPT="${{PROMPT}}"
            function __shpool__reset_rprompt() {{
                PROMPT="${{SHPOOL__OLD_PROMPT}}"
            }}
            precmd_functions[1,0]=(__shpool__reset_rprompt)
            function __shpool__prompt_command() {{
               PROMPT="{prompt_prefix}${{PROMPT}}"
            }}
            precmd_functions+=(__shpool__prompt_command)
        "#
        ),
        (_, Ok(KnownShell::Fish)) => format!(
            r#"
            functions --copy fish_prompt shpool__old_prompt
            function fish_prompt; echo -n "{prompt_prefix}"; shpool__old_prompt; end
        "#
        ),
        (_, Err(e)) => {
            warn!("could not sniff shell: {}", e);

            // not the end of the world, we will just not inject a prompt prefix
            String::new()
        }
    };

    if !start_cmd.is_empty() {
        script.push('\n');
        script.push_str(start_cmd);
        script.push('\n');
    }

    // With this magic env var set, `shpool daemon` will just
    // print the prompt sentinel and immediately exit. We do
    // this rather than `echo $PROMPT_SENTINEL` because different
    // shells have subtly different echo behavior which makes it
    // hard to make the scanner work right.
    let exe_path =
        exe::current().context("getting current exe path")?.to_string_lossy().into_owned();
    script.push_str(sentinel_cmd("prompt", &exe_path).as_str());

    debug!("injecting shell startup script '{}'", script);
    pty_master.write_all(script.as_bytes()).context("running prefix script")?;

    Ok(())
}

/// Substitute the session name into the prompt prefix. The name gets
/// embedded in a double-quoted shell string, so shell-active characters
/// in it must be escaped; otherwise a name like 'x$(cmd)' would run
/// commands on every prompt render (the prefix itself is the user's own
/// config and is deliberately left as is).
fn resolve_prompt_prefix(prompt_prefix: &str, session_name: &str) -> String {
    let mut escaped_name = String::with_capacity(session_name.len());
    for c in session_name.chars() {
        if matches!(c, '\\' | '"' | '$' | '`') {
            escaped_name.push('\\');
        }
        escaped_name.push(c);
    }
    prompt_prefix.replace("$SHPOOL_SESSION_NAME", &escaped_name)
}

/// Build the command injected into the shell to print a sentinel. The
/// exe path is quoted since it can contain spaces or other shell-active
/// characters.
fn sentinel_cmd(kind: &str, exe_path: &str) -> String {
    let mut escaped_exe = String::with_capacity(exe_path.len());
    for c in exe_path.chars() {
        if matches!(c, '\\' | '"' | '$' | '`') {
            escaped_exe.push('\\');
        }
        escaped_exe.push(c);
    }
    format!("\n {SENTINEL_FLAG_VAR}={kind} \"{escaped_exe}\" daemon\n")
}

#[instrument(skip_all)]
fn wait_for_startup(pty_master: &mut shpool_pty::fork::Master) -> anyhow::Result<()> {
    test_hooks::emit("wait-for-startup-enter");
    let mut startup_sentinel_scanner = SentinelScanner::new(STARTUP_SENTINEL);
    let mut query_answerer = TerminalQueryAnswerer::new();
    let exe_path =
        exe::current().context("getting current exe path")?.to_string_lossy().into_owned();

    pty_master
        .write_all(sentinel_cmd("startup", &exe_path).as_bytes())
        .context("running startup sentinel script")?;

    let watchable_master = pty_master.clone();
    let mut poll_fds = [poll::PollFd::new(
        watchable_master.borrow_fd(),
        PollFlags::POLLIN | PollFlags::POLLHUP | PollFlags::POLLERR,
    )];

    // Allow tests to shrink the startup timeout so timeout-path behavior
    // can be exercised without waiting out the full real-world budget.
    let timeout = std::env::var("SHPOOL_TEST__STARTUP_SENTINEL_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map(time::Duration::from_millis)
        .unwrap_or(SENTINEL_POLL_TIMEOUT);
    let deadline = time::Instant::now() + timeout;
    let mut buf: [u8; 2048] = [0; 2048];
    loop {
        if time::Instant::now() > deadline {
            return Err(anyhow!("timed out waiting for shell startup"));
        }
        let nready = match poll::poll(&mut poll_fds, SENTINEL_POLL_MS) {
            Ok(n) => n,
            Err(e) => {
                error!("polling pty master: {:?}", e);
                return Err(e)?;
            }
        };
        if nready == 0 {
            // if timeout
            continue;
        }
        if nready != 1 {
            return Err(anyhow!("sentinal scan: expected exactly 1 ready fd"));
        }

        let len = pty_master.read(&mut buf).context("reading chunk to scan for startup")?;
        if len == 0 {
            return Err(anyhow!("EOF during shell startup"));
        }
        let buf = &buf[..len];
        debug!("buf='{}'", String::from_utf8_lossy(buf));
        for byte in buf.iter() {
            // Output is withheld from the client while we scan for the
            // sentinel, so any terminal query the shell makes during
            // startup (e.g. fish's Primary Device Attributes probe) can
            // never be answered by the user's real terminal. Some shells
            // block waiting for the answer before they read commands,
            // which would deadlock with us until they time out, so
            // answer on the terminal's behalf.
            if let Some(reply) = query_answerer.transition(*byte) {
                info!("answering terminal query during startup scan");
                pty_master.write_all(reply).context("answering terminal query")?;
            }
            if startup_sentinel_scanner.transition(*byte) {
                // This might drop trailing data from the chunk we just read, but
                // it should be fine since we are about to inject the prompt setup
                // stuff anyway, and shell.rs will scan for the prompt setup sentinel
                // in order to handle the smooth handoff.
                return Ok(());
            }
        }
    }
}

/// Scans raw shell output for terminal queries that demand an answer
/// (the kind a shell may block on at startup) and produces a canned
/// response for each completed query.
struct TerminalQueryAnswerer {
    /// Bytes of the escape sequence collected so far. Empty means we are
    /// not inside an escape sequence; otherwise it holds `ESC` `[` and
    /// any parameter bytes seen so far.
    pending: Vec<u8>,
}

impl TerminalQueryAnswerer {
    const MAX_PENDING: usize = 16;

    fn new() -> Self {
        TerminalQueryAnswerer { pending: vec![] }
    }

    /// Pump the given output byte through the scanner. Returns the canned
    /// response to write back to the pty whenever a query completes.
    fn transition(&mut self, byte: u8) -> Option<&'static [u8]> {
        match (self.pending.len(), byte) {
            (0, 0x1b) => {
                self.pending.push(byte);
                None
            }
            (0, _) => None,
            (1, b'[') => {
                self.pending.push(byte);
                None
            }
            (1, _) => {
                self.pending.clear();
                None
            }
            // accumulate parameter and intermediate bytes
            (_, b'0'..=b'9') | (_, b';') | (_, b'?') | (_, b'>') | (_, b'=') => {
                if self.pending.len() >= Self::MAX_PENDING {
                    self.pending.clear();
                } else {
                    self.pending.push(byte);
                }
                None
            }
            (_, final_byte) => {
                let params = &self.pending[2..];
                let reply: Option<&'static [u8]> = match (params, final_byte) {
                    // Primary Device Attributes (DA1): claim to be a VT102
                    ([], b'c') | ([b'0'], b'c') => Some(b"\x1b[?6c"),
                    // Secondary Device Attributes (DA2)
                    ([b'>'], b'c') | ([b'>', b'0'], b'c') => Some(b"\x1b[>0;0;0c"),
                    // Device Status Report: terminal OK
                    ([b'5'], b'n') => Some(b"\x1b[0n"),
                    // Device Status Report: cursor position
                    ([b'6'], b'n') => Some(b"\x1b[1;1R"),
                    _ => None,
                };
                self.pending.clear();
                reply
            }
        }
    }
}

/// Determine the shell process running under the given pid by examining
/// `/proc/<pid>/exe`.
#[instrument(skip_all)]
fn sniff_shell(pid: libc::pid_t) -> anyhow::Result<KnownShell> {
    let shell_proc_name =
        libproc::proc_pid::name(pid).map_err(|e| anyhow!("determining subproc name: {:?}", e))?;
    info!("shell_proc_name: {}", shell_proc_name);

    if shell_proc_name.ends_with("bash") {
        Ok(KnownShell::Bash)
    } else if shell_proc_name.ends_with("zsh") {
        Ok(KnownShell::Zsh)
    } else if shell_proc_name.ends_with("fish") {
        Ok(KnownShell::Fish)
    } else {
        Err(anyhow!("unknown shell: {:?}", shell_proc_name))
    }
}

/// A trie for scanning through shell output to look for the sentinel.
pub struct SentinelScanner {
    scanner: Trie<u8, (), Vec<Option<usize>>>,
    cursor: TrieCursor,
    num_matches: usize,
    /// The bytes of the current partial match, bounded by the sentinel
    /// length. Used to restart matching when a partial match fails on a
    /// byte that could itself sit inside a fresh match (e.g. a sentinel
    /// directly preceded by a prefix of itself).
    history: Vec<u8>,
}

impl SentinelScanner {
    /// Create a new sentinel scanner.
    pub fn new(sentinel: &str) -> Self {
        let mut scanner = Trie::new();
        scanner.insert(sentinel.bytes(), ());

        SentinelScanner { scanner, cursor: TrieCursor::Start, num_matches: 0, history: vec![] }
    }

    // Pump the given byte through the scanner, returning true if the underlying
    // shell has finished printing the sentinel value.
    pub fn transition(&mut self, byte: u8) -> bool {
        self.history.push(byte);
        self.cursor = self.scanner.advance(self.cursor, byte);
        match self.cursor {
            TrieCursor::NoMatch => {
                // The pending match failed, but a suffix of it (ending at
                // the current byte) may begin a fresh match; resume from
                // the longest such suffix.
                let hlen = self.history.len();
                for suffix_len in (1..hlen).rev() {
                    let mut cursor = TrieCursor::Start;
                    for b in self.history[hlen - suffix_len..].iter() {
                        cursor = self.scanner.advance(cursor, *b);
                        if let TrieCursor::NoMatch = cursor {
                            break;
                        }
                    }
                    if let TrieCursor::Match { .. } = cursor {
                        self.cursor = cursor;
                        self.history.drain(..hlen - suffix_len);
                        return false;
                    }
                }
                self.cursor = TrieCursor::Start;
                self.history.clear();
                false
            }
            TrieCursor::Match { is_partial, .. } if !is_partial => {
                self.cursor = TrieCursor::Start;
                self.history.clear();
                self.num_matches += 1;
                debug!("got prompt sentinel match #{}", self.num_matches);
                self.num_matches == 1
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    fn replies_for(answerer: &mut TerminalQueryAnswerer, bytes: &[u8]) -> Vec<&'static [u8]> {
        bytes.iter().filter_map(|b| answerer.transition(*b)).collect()
    }

    #[test]
    fn test_prompt_prefix_escaping() {
        // shell-active characters in the session name must not escape the
        // double-quoted string they get embedded in
        assert_eq!(
            resolve_prompt_prefix("$SHPOOL_SESSION_NAME> ", r#"x$(date)"#),
            r#"x\$(date)> "#
        );
        assert_eq!(resolve_prompt_prefix("$SHPOOL_SESSION_NAME> ", r#"a"b"#), r#"a\"b> "#);
        assert_eq!(resolve_prompt_prefix("$SHPOOL_SESSION_NAME> ", "a`b"), "a\\`b> ");
        assert_eq!(resolve_prompt_prefix("$SHPOOL_SESSION_NAME> ", r"a\b"), r"a\\b> ");
        // plain names pass through untouched
        assert_eq!(resolve_prompt_prefix("$SHPOOL_SESSION_NAME> ", "work"), "work> ");
        // the user's own prefix is deliberately not escaped
        assert_eq!(resolve_prompt_prefix("$(tput bold)pre ", "work"), "$(tput bold)pre ");
    }

    #[test]
    fn test_sentinel_cmd_quotes_exe_path() {
        let cmd = sentinel_cmd("startup", "/path with space/shpool");
        assert!(cmd.contains("\"/path with space/shpool\" daemon"), "exe path not quoted: {cmd:?}");

        let cmd = sentinel_cmd("prompt", r#"/funky"path/shpool"#);
        assert!(cmd.contains(r#""/funky\"path/shpool" daemon"#), "quote not escaped: {cmd:?}");
    }

    #[test]
    fn test_sentinel_scanner_restart() {
        // a failed partial match must not eat the start of a real
        // sentinel: here the output contains a prefix of the sentinel
        // immediately followed by the real thing
        let mut scanner = SentinelScanner::new(STARTUP_SENTINEL);
        let input = format!("SHPOOL_{STARTUP_SENTINEL} trailing");
        let mut matched = false;
        for byte in input.bytes() {
            if scanner.transition(byte) {
                matched = true;
            }
        }
        assert!(matched, "sentinel preceded by a prefix of itself was missed");

        // plain matches still work
        let mut scanner = SentinelScanner::new(STARTUP_SENTINEL);
        let input = format!("some banner {STARTUP_SENTINEL} more");
        assert!(input.bytes().any(|b| scanner.transition(b)));

        // and only the first match fires
        let mut scanner = SentinelScanner::new(STARTUP_SENTINEL);
        let input = format!("{STARTUP_SENTINEL}{STARTUP_SENTINEL}");
        assert_eq!(input.bytes().filter(|b| scanner.transition(*b)).count(), 1);
    }

    #[test]
    fn test_query_answerer() {
        let mut answerer = TerminalQueryAnswerer::new();

        // fish's startup Primary Device Attributes probe must be answered,
        // otherwise fish blocks for seconds before reading commands
        assert_eq!(replies_for(&mut answerer, b"\x1b[c"), vec![b"\x1b[?6c" as &[u8]]);
        assert_eq!(replies_for(&mut answerer, b"\x1b[0c"), vec![b"\x1b[?6c" as &[u8]]);

        // queries embedded in other output are still spotted
        assert_eq!(
            replies_for(&mut answerer, b"some banner\x1b[6nmore output"),
            vec![b"\x1b[1;1R" as &[u8]]
        );

        // secondary DA and status report
        assert_eq!(replies_for(&mut answerer, b"\x1b[>c"), vec![b"\x1b[>0;0;0c" as &[u8]]);
        assert_eq!(replies_for(&mut answerer, b"\x1b[5n"), vec![b"\x1b[0n" as &[u8]]);

        // ordinary escape sequences in shell output get no answer
        assert_eq!(replies_for(&mut answerer, b"\x1b[31mred\x1b[0m"), Vec::<&[u8]>::new());
        assert_eq!(replies_for(&mut answerer, b"\x1b[2J\x1b[H"), Vec::<&[u8]>::new());
        // non-CSI escapes get no answer and do not poison the scanner
        assert_eq!(replies_for(&mut answerer, b"\x1bMplain text"), Vec::<&[u8]>::new());
        assert_eq!(replies_for(&mut answerer, b"\x1b[c"), vec![b"\x1b[?6c" as &[u8]]);

        // an overlong parameter list is abandoned rather than buffered forever
        let mut long_query = b"\x1b[".to_vec();
        long_query.extend(std::iter::repeat_n(b'1', 64));
        long_query.push(b'c');
        assert_eq!(replies_for(&mut answerer, &long_query), Vec::<&[u8]>::new());
    }
}
