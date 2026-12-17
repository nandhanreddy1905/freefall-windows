//! Freefall tray app for Windows (stage 1: tray icon and shortcut).
//!
//! The app is a thin front end. It starts the brain once and keeps it while
//! the app runs, then runs the existing `freefall-windows` client once per
//! request, with that brain's URL and owner token. Everything that captures
//! the screen, reads accessibility, acts, and stops on Esc twice stays in
//! `freefall-windows`, unchanged.
//!
//! This module holds the parts that decide something, tested on any OS:
//! the client's arguments, who the brain shares with, the consent text and
//! how a run ended. The Win32 window, tray icon and shortcut are in `win`.

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use freefall_client_core::owner::{self, Listener, Place};
use freefall_client_core::protocol::DEFAULT_BRAIN_URL;
use freefall_client_core::transport::loopback_addr;
use freefall_windows::brain::{self, StartedBrain};

#[cfg(windows)]
pub mod win;

/// The client binary this app runs, next to the app's own exe.
pub const CLIENT_EXE: &str = "freefall-windows.exe";
/// The shortcut that opens the request box.
pub const HOTKEY_LABEL: &str = "Ctrl+Shift+Space";
/// How long one request may run before the client gives up.
pub const REQUEST_SECONDS: u64 = 120;

/// What a request may do. Drive (real mouse and keyboard) stays off until the
/// consent screen of a later stage exists; `freefall-windows` refuses it too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Plans on the real screen and shows where it would act; acts nowhere.
    DryRun,
    /// Explains, points and draws; never acts.
    Guide,
}

impl Mode {
    pub fn flag(self) -> &'static str {
        match self {
            Mode::DryRun => "dry-run",
            Mode::Guide => "guide",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Mode::DryRun => "Dry run (shows where it would act, clicks nothing)",
            Mode::Guide => "Guide (explains and points, never acts)",
        }
    }
}

/// The client next to `app_exe`.
pub fn client_path(app_exe: &Path) -> PathBuf {
    app_exe.with_file_name(CLIENT_EXE)
}

/// The arguments of the connection check: no `--text`, so the client
/// captures nothing and only prints who the brain shares with.
pub fn check_args(brain: &str) -> Vec<String> {
    vec!["--brain".into(), brain.into()]
}

/// The arguments of one request. `--yes` only after the user accepted the
/// sharing line in this app (see [`needs_consent`]).
pub fn request_args(brain: &str, text: &str, mode: Mode) -> Result<Vec<String>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("Type what you want Freefall to do first.".into());
    }
    Ok(vec![
        "--brain".into(),
        brain.into(),
        "--text".into(),
        text.into(),
        "--mode".into(),
        mode.flag().into(),
        "--seconds".into(),
        REQUEST_SECONDS.to_string(),
        "--yes".into(),
    ])
}

/// Who the brain shares the screen, text and audio with, from the line the
/// client prints at the start of every run (`disclosure::line`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sharing {
    /// Hosted services, as the client names them with their jobs.
    Hosted(String),
    /// Everything stays on this computer.
    Local,
}

const HOSTED_PREFIX: &str = "hosted services the brain sends screen, text or audio to: ";
const LOCAL_PREFIX: &str = "hosted services: none";

/// The sharing line among a run's output lines; None when the client printed
/// none (it failed before the session started).
pub fn sharing(lines: &[String]) -> Option<Sharing> {
    lines.iter().find_map(|l| {
        if let Some(rest) = l.strip_prefix(HOSTED_PREFIX) {
            Some(Sharing::Hosted(rest.trim().to_string()))
        } else if l.starts_with(LOCAL_PREFIX) {
            Some(Sharing::Local)
        } else {
            None
        }
    })
}

/// Whether to ask before this request: always the first time, and again
/// whenever the recipients changed since the user last said yes.
pub fn needs_consent(now: &Sharing, accepted: Option<&Sharing>) -> bool {
    accepted != Some(now)
}

/// The question before the first frame, as the client's own consent step.
pub fn consent_text(s: &Sharing) -> String {
    let whom = match s {
        Sharing::Hosted(services) => services.clone(),
        Sharing::Local => "the brain on this computer only (no hosted service)".into(),
    };
    format!(
        "Freefall sends your screen, the text you type and the text of the app you use to:\n\n{whom}\n\n\
         while each request runs. Windows draws a yellow border around what is shared. \
         Press Esc twice to stop a request.\n\nAccept?"
    )
}

/// One line for how a client run ended, from its exit code (None: stopped
/// from the tray). Codes as `freefall-windows` documents them.
pub fn exit_summary(code: Option<i32>) -> &'static str {
    match code {
        Some(0) => "Done.",
        Some(1) => "Stopped: the brain stopped the task, time ran out, or the run failed (see above).",
        Some(2) => "The client refused the arguments (see above).",
        Some(3) => "Another Freefall is running. Close it and try again.",
        Some(_) => "The client ended with an unexpected code (see above).",
        None => "Stopped from the tray.",
    }
}

/// The brain this app talks to while it runs.
pub struct Brain {
    pub url: String,
    /// The token the brain proves; None for a brain this app did not start.
    pub token: Option<String>,
    /// The brain this app started; dropping it stops the brain.
    started: Option<StartedBrain>,
    /// Shown in the log once: where the brain came from.
    pub note: String,
}

impl Brain {
    /// The environment a client run gets so it verifies this brain
    /// (`owner::from_env`): the token and the URL it belongs to.
    pub fn client_env(&self) -> Vec<(&'static str, String)> {
        match &self.token {
            Some(t) => vec![(owner::TOKEN_ENV, t.clone()), (owner::BRAIN_ENV, self.url.clone())],
            None => Vec::new(),
        }
    }

    /// Why the brain this app started has exited, if it has.
    pub fn exited(&mut self) -> Option<String> {
        self.started.as_mut()?.exited()
    }
}

/// Start the bundled brain once for the app's lifetime, as
/// `freefall_windows::brain::ensure` does for one run. A Freefall brain that
/// already listens (`freefall-brain.cmd`, a dev `make brain`) is used as it
/// is, unverified. Outside an install with nothing listening, says how to
/// start one.
pub fn start_brain(client: &Path) -> Result<Brain, String> {
    start_brain_with(client, DEFAULT_BRAIN_URL, &|a| {
        owner::listener(a, Duration::from_secs(1))
    })
}

pub fn start_brain_with(
    client: &Path,
    url: &str,
    probe: &dyn Fn(std::net::SocketAddr) -> Listener,
) -> Result<Brain, String> {
    let addr = loopback_addr(url)?;
    let python = brain::bundled_python(client);
    match (owner::place(addr, probe)?, python) {
        (Place::Use(addr), _) => Ok(Brain {
            url: owner::url(addr),
            token: None,
            started: None,
            note: format!("Using the Freefall brain already running at {addr} (not started by this app)."),
        }),
        (Place::Start { .. }, None) => Err(format!(
            "No brain is running and none is bundled next to {}.\n{}",
            client.display(),
            brain::START_HINT
        )),
        (Place::Start { addr, moved }, Some(python)) => {
            let token = owner::random_hex()?;
            let mut cmd = brain::command(&python, addr, &token);
            hide_console(&mut cmd);
            let started = StartedBrain::start(cmd, addr, brain::START_WAIT)?;
            let mut note = format!("Started the bundled brain on {addr}. It stops when you quit Freefall.");
            if let Some(m) = moved {
                note = format!("{m}\n{note}");
            }
            for n in started.notes() {
                note.push('\n');
                note.push_str(&n);
            }
            Ok(Brain {
                url: owner::url(addr),
                token: Some(token),
                started: Some(started),
                note,
            })
        }
    }
}

/// A windowed app has no console, so a console child would open one of its
/// own: the brain and the client run without a window.
fn hide_console(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

/// The client run in progress, shared with the tray's Stop item.
pub type Running = Arc<Mutex<Option<Child>>>;

/// Run the client once with `args` and `env`, handing each stdout and stderr
/// line to `line` as it comes. Returns the exit code (None when it was killed
/// through `running`). While it runs, `running` holds the child.
pub fn run_client(
    client: &Path,
    args: &[String],
    env: &[(&'static str, String)],
    running: &Running,
    line: impl Fn(String) + Send + Sync + 'static,
) -> Result<Option<i32>, String> {
    let mut cmd = Command::new(client);
    cmd.args(args)
        .envs(env.iter().map(|(k, v)| (*k, v.as_str())))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    hide_console(&mut cmd);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("cannot start {}: {e}", client.display()))?;
    let line = Arc::new(line);
    let mut readers = Vec::new();
    if let Some(out) = child.stdout.take() {
        readers.push(forward(out, line.clone()));
    }
    if let Some(err) = child.stderr.take() {
        readers.push(forward(err, line.clone()));
    }
    *running.lock().unwrap_or_else(|e| e.into_inner()) = Some(child);
    // Poll so the Stop item can take the child out of `running` and kill it.
    let status = loop {
        let mut slot = running.lock().unwrap_or_else(|e| e.into_inner());
        match slot.as_mut() {
            None => break None, // killed from the tray
            Some(c) => match c.try_wait() {
                Ok(Some(status)) => {
                    slot.take();
                    break Some(status);
                }
                Ok(None) => {}
                Err(e) => {
                    slot.take();
                    return Err(format!("lost the client: {e}"));
                }
            },
        }
        drop(slot);
        std::thread::sleep(Duration::from_millis(100));
    };
    for r in readers {
        let _ = r.join();
    }
    Ok(status.and_then(|s| s.code()))
}

/// Stop the client run in progress, if any. True when one was stopped.
pub fn stop(running: &Running) -> bool {
    let child = running.lock().unwrap_or_else(|e| e.into_inner()).take();
    match child {
        Some(mut c) => {
            // Killing skips the client's own exit path, which lets go of keys
            // the agent holds. Dry run and Guide never hold keys; before
            // Drive is offered (a later stage), Stop must ask the client to
            // stop instead of killing it.
            let _ = c.kill();
            let _ = c.wait();
            true
        }
        None => false,
    }
}

fn forward(
    r: impl Read + Send + 'static,
    line: Arc<impl Fn(String) + Send + Sync + 'static>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut reader = BufReader::new(r);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let text = String::from_utf8_lossy(&buf);
                    let text = text.trim_end_matches(['\r', '\n']);
                    if !text.is_empty() {
                        line(text.to_string());
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn request_args_carry_the_text_mode_and_yes() {
        let a = request_args("ws://127.0.0.1:8765/v1/session", "  open notepad ", Mode::Guide).unwrap();
        assert_eq!(
            a,
            lines(&[
                "--brain",
                "ws://127.0.0.1:8765/v1/session",
                "--text",
                "open notepad",
                "--mode",
                "guide",
                "--seconds",
                "120",
                "--yes"
            ])
        );
    }

    #[test]
    fn a_blank_request_is_refused_before_the_client_runs() {
        assert!(request_args("ws://x", "   ", Mode::DryRun).is_err());
    }

    #[test]
    fn the_check_sends_no_text() {
        assert!(!check_args("ws://x").iter().any(|a| a == "--text"));
    }

    #[test]
    fn the_arguments_parse_in_the_client_as_given() {
        // The client's own parser accepts what this app sends.
        let a = request_args(DEFAULT_BRAIN_URL, "scroll down", Mode::DryRun).unwrap();
        let parsed = freefall_client_core::runner::parse_args(&a).unwrap();
        assert_eq!(parsed.text.as_deref(), Some("scroll down"));
        assert!(parsed.yes);
        assert_eq!(parsed.seconds, REQUEST_SECONDS);
        assert!(freefall_client_core::runner::parse_args(&check_args(DEFAULT_BRAIN_URL)).is_ok());
    }

    #[test]
    fn sharing_reads_the_clients_hosted_line() {
        let out = lines(&[
            "session s1 with brain",
            "brain verified: it is the brain this launch started",
            "hosted services the brain sends screen, text or audio to: Anthropic (planner, safety check)",
            "connected, no screen sent (no --text: connection check only)",
        ]);
        assert_eq!(
            sharing(&out),
            Some(Sharing::Hosted("Anthropic (planner, safety check)".into()))
        );
    }

    #[test]
    fn sharing_reads_the_local_line() {
        let out = lines(&[
            "hosted services: none, the brain's planner, safety check and speech-to-text stay on this computer",
        ]);
        assert_eq!(sharing(&out), Some(Sharing::Local));
        assert_eq!(sharing(&lines(&["error: cannot reach the brain"])), None);
    }

    #[test]
    fn consent_is_asked_first_and_again_when_recipients_change() {
        let a = Sharing::Hosted("OpenAI (planner)".into());
        let b = Sharing::Hosted("OpenAI (planner); Google (safety check)".into());
        assert!(needs_consent(&a, None));
        assert!(!needs_consent(&a, Some(&a)));
        assert!(needs_consent(&b, Some(&a)));
        assert!(consent_text(&b).contains("Google (safety check)"));
    }

    #[test]
    fn exit_codes_read_as_the_client_documents_them() {
        assert_eq!(exit_summary(Some(0)), "Done.");
        assert!(exit_summary(Some(3)).contains("Another Freefall"));
        assert!(exit_summary(None).contains("tray"));
    }

    #[test]
    fn the_client_sits_next_to_the_app() {
        let p = client_path(Path::new("C:/Program Files/Freefall/bin/freefall-tray.exe"));
        assert_eq!(p, Path::new("C:/Program Files/Freefall/bin/freefall-windows.exe"));
    }

    #[test]
    fn without_a_bundled_brain_or_a_running_one_it_says_how_to_start() {
        let err = start_brain_with(
            Path::new("/nowhere/bin/freefall-windows.exe"),
            DEFAULT_BRAIN_URL,
            &|_| Listener::Nothing,
        )
        .err()
        .unwrap();
        assert!(err.contains("freefall-brain.cmd"), "{err}");
    }

    #[test]
    fn a_running_brain_is_used_unverified() {
        let b = start_brain_with(
            Path::new("/nowhere/bin/freefall-windows.exe"),
            DEFAULT_BRAIN_URL,
            &|_| Listener::Freefall,
        )
        .unwrap();
        assert_eq!(b.url, DEFAULT_BRAIN_URL);
        assert!(b.client_env().is_empty());
    }

    #[cfg(unix)]
    mod process {
        use super::*;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::mpsc;

        fn fake_client(name: &str, body: &str) -> PathBuf {
            let dir = std::env::temp_dir().join(format!("freefall-tray-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let p = dir.join("client.sh");
            std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        }

        #[test]
        fn lines_and_the_exit_code_come_back() {
            let c = fake_client(
                "ok",
                "echo \"got $*\"; echo \"token=$FREEFALL_OWNER_TOKEN\" >&2; exit 1",
            );
            let (tx, rx) = mpsc::channel();
            let running: Running = Arc::default();
            let code = run_client(
                &c,
                &lines(&["--text", "hi"]),
                &[("FREEFALL_OWNER_TOKEN", "abc".into())],
                &running,
                move |l| tx.send(l).unwrap(),
            )
            .unwrap();
            assert_eq!(code, Some(1));
            let mut got: Vec<String> = rx.try_iter().collect();
            got.sort();
            assert_eq!(got, lines(&["got --text hi", "token=abc"]));
            assert!(running.lock().unwrap().is_none());
        }

        #[test]
        fn stop_ends_a_running_client() {
            let c = fake_client("stop", "echo started; exec sleep 30");
            let running: Running = Arc::default();
            let r2 = running.clone();
            let t = std::thread::spawn(move || run_client(&c, &[], &[], &r2, |_| {}));
            while running.lock().unwrap().is_none() {
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(stop(&running));
            assert_eq!(t.join().unwrap().unwrap(), None);
            assert!(!stop(&running));
        }
    }
}
