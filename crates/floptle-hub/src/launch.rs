//! Launching the editor for a project, per-OS.

use crate::registry::{Install, Project};
use std::path::Path;
use std::process::Command;

/// The command that launches `install`'s editor with `project_path` as its positional arg
/// (the path the editor opens). macOS opens a `Floptle.app` bundle if present (via `open
/// -a … --args`), else the flat binary; Windows/Linux run the binary directly.
pub fn launch_command(install: &Install, project_path: &Path) -> Command {
    #[cfg(target_os = "macos")]
    {
        let app = install.path.join("Floptle.app");
        if app.is_dir() {
            let mut c = Command::new("open");
            c.arg("-a").arg(&app).arg("--args").arg(project_path);
            return c;
        }
    }
    let mut c = Command::new(install.editor_bin());
    c.arg(project_path);
    c
}

/// The OS command that opens `path` in the system file manager (Explorer / Finder / the
/// user's `xdg-open` handler). Pure construction so it stays unit-testable.
pub fn reveal_command(path: &Path) -> Command {
    let program = if cfg!(target_os = "windows") {
        "explorer"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let mut c = Command::new(program);
    c.arg(path);
    c
}

/// Open `path` in the system file manager, detached. Best-effort — returns an error string
/// if the opener can't be spawned (e.g. no `xdg-open` installed).
pub fn reveal(path: &Path) -> Result<(), String> {
    let child = reveal_command(path)
        .spawn()
        .map_err(|e| format!("could not open {}: {e}", path.display()))?;
    // Reap the (usually short-lived) opener on a detached thread so a long Hub session
    // doesn't accumulate zombies on unix — same as launch().
    std::thread::spawn(move || {
        let mut child = child;
        let _ = child.wait();
    });
    Ok(())
}

/// How many editor logs are kept, and how large one may grow before the
/// editor is pointed at a fresh one instead.
pub const KEEP_LOGS: usize = 5;
pub const MAX_LOG_BYTES: u64 = 20 * 1024 * 1024;

/// Where the editor's terminal output goes when the Hub launches it.
///
/// **The editor inherited the Hub's stdout and stderr**, and the Hub is a
/// desktop app: those descriptors are whatever the desktop handed it — often a
/// pipe nobody reads, or a terminal that has since closed. A write to a dead
/// descriptor fails, and the editor's Console mirror wrote there on every
/// line. Its own file removes that case entirely, and gives support something
/// to ask for. `None` when the directory cannot be made; the caller then hands
/// the editor `/dev/null`-shaped handles rather than the Hub's.
pub fn editor_log_file(logs_dir: &Path) -> Option<(std::fs::File, std::path::PathBuf)> {
    std::fs::create_dir_all(logs_dir).ok()?;
    prune_logs(logs_dir);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut path = logs_dir.join(format!("editor-{stamp}.log"));
    // Two launches in one second share a stamp; the second gets a suffix
    // rather than the first's file.
    let mut n = 1;
    while path.exists() {
        path = logs_dir.join(format!("editor-{stamp}-{n}.log"));
        n += 1;
    }
    std::fs::File::create(&path).ok().map(|f| (f, path))
}

/// Keep the newest [`KEEP_LOGS`] editor logs and drop the rest, oldest first.
/// A log past [`MAX_LOG_BYTES`] is dropped too — it is a run that printed
/// something every frame for hours, and nothing in it is worth its disk.
pub fn prune_logs(logs_dir: &Path) {
    let Ok(rd) = std::fs::read_dir(logs_dir) else { return };
    let mut logs: Vec<(std::path::PathBuf, std::time::SystemTime, u64)> = rd
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            let name = p.file_name()?.to_str()?;
            if !(name.starts_with("editor-") && name.ends_with(".log")) {
                return None;
            }
            let m = e.metadata().ok()?;
            Some((p, m.modified().ok()?, m.len()))
        })
        .collect();
    // A signal file left by a Hub that closed while an editor was opening.
    if let Ok(rd) = std::fs::read_dir(logs_dir) {
        for e in rd.flatten() {
            let p = e.path();
            let stale = e.metadata().ok().and_then(|m| m.modified().ok()).and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > std::time::Duration::from_secs(3600));
            if stale && p.extension().is_some_and(|x| x == "signal") {
                let _ = std::fs::remove_file(p);
            }
        }
    }
    logs.sort_by_key(|l| std::cmp::Reverse(l.1));
    // Oversized ones go first, then everything past the count — so a huge log
    // does not also cost a small one its place.
    let mut kept = 0;
    for (p, _, len) in &logs {
        if *len > MAX_LOG_BYTES || kept + 1 >= KEEP_LOGS {
            let _ = std::fs::remove_file(p);
        } else {
            kept += 1;
        }
    }
}

/// The variable the Hub sets to a file path for the editor it launches; the
/// editor writes that file once its project is open. Named in the editor's
/// `opening.rs` too.
pub const OPEN_SIGNAL_ENV: &str = "FLOPTLE_OPEN_SIGNAL";

/// The first engine whose editor writes [`OPEN_SIGNAL_ENV`]'s file. An older
/// one never will, so the Hub waits for it only briefly.
pub const FIRST_SIGNALLING_ENGINE: &str = "0.120.2-dev.1703";

/// How long the Hub shows "Opening…" for an editor that will say when it is
/// open, and for one that will not.
pub const PATIENCE: std::time::Duration = std::time::Duration::from_secs(180);
pub const PATIENCE_OLDER: std::time::Duration = std::time::Duration::from_secs(6);

/// An editor the Hub launched, until its project is open.
pub struct Launched {
    signal: std::path::PathBuf,
    log: Option<std::path::PathBuf>,
    /// The launched process's exit code, when it exits (`None` inside: killed
    /// by a signal).
    exited: std::sync::mpsc::Receiver<Option<i32>>,
    started: std::time::Instant,
    patience: std::time::Duration,
    /// Launched through an opener (`open -a` on macOS) that exits as soon as
    /// it has handed over, so its exit says nothing about the editor.
    via_opener: bool,
}

/// Where a launched editor has got to.
#[derive(Debug, PartialEq)]
pub enum OpenState {
    Opening,
    Opened,
    /// It closed before its project opened, and why, as far as the Hub can tell.
    Failed(String),
}

impl Launched {
    /// Where the editor has got to now. Once this answers anything but
    /// `Opening`, stop asking.
    pub fn poll(&mut self) -> OpenState {
        if self.signal.exists() {
            let _ = std::fs::remove_file(&self.signal);
            return OpenState::Opened;
        }
        match self.exited.try_recv() {
            Ok(Some(0)) if self.via_opener => {}
            Ok(Some(0)) => return OpenState::Opened,
            Ok(code) => return OpenState::Failed(self.failure(code)),
            Err(_) => {}
        }
        if self.started.elapsed() > self.patience {
            return OpenState::Opened;
        }
        OpenState::Opening
    }

    /// The words for an editor that closed while opening: its exit code, the
    /// last thing it printed, and where the rest is.
    fn failure(&self, code: Option<i32>) -> String {
        let how = code.map_or_else(|| "was stopped".to_string(), |c| format!("exited with code {c}"));
        let mut out = format!("the editor closed before the project opened ({how})");
        if let Some(log) = &self.log {
            let last = std::fs::read_to_string(log)
                .ok()
                .and_then(|t| t.lines().rev().find(|l| !l.trim().is_empty()).map(|l| l.trim().to_string()));
            if let Some(last) = last {
                let last: String = last.chars().take(160).collect();
                out.push_str(&format!(": {last}"));
            }
            out.push_str(&format!(" — log: {}", log.display()));
        }
        out
    }
}

/// Launch the editor for `project` using `install`, detached — the Hub keeps running.
/// Errors (without spawning) if the install is missing its binary or the project is gone.
///
/// The editor's stdout and stderr go to a file under `logs_dir` (see
/// [`editor_log_file`]), or nowhere at all — never to the Hub's own, which
/// may be a descriptor nothing is reading.
///
/// The answer is watched until the project is open — see [`Launched::poll`].
pub fn launch(install: &Install, project: &Project, logs_dir: &Path) -> Result<Launched, String> {
    if !install.is_valid() {
        return Err(format!("engine {} is missing its editor binary", install.version));
    }
    if !project.exists() {
        return Err(format!("project folder is gone: {}", project.path.display()));
    }
    let (out, err, log) = match editor_log_file(logs_dir) {
        Some((f, path)) => {
            let e = f.try_clone().map(std::process::Stdio::from).unwrap_or_else(|_| std::process::Stdio::null());
            (std::process::Stdio::from(f), e, Some(path))
        }
        None => (std::process::Stdio::null(), std::process::Stdio::null(), None),
    };
    let signal = match &log {
        Some(l) => l.with_extension("signal"),
        None => std::env::temp_dir().join(format!(
            "floptle-opened-{}-{}.signal",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos())
        )),
    };
    let _ = std::fs::remove_file(&signal);
    let mut cmd = launch_command(install, &project.path);
    let via_opener = cmd.get_program() == "open";
    let child = cmd
        .current_dir(&project.path)
        .env(OPEN_SIGNAL_ENV, &signal)
        .stdin(std::process::Stdio::null())
        .stdout(out)
        .stderr(err)
        .spawn()
        .map_err(|e| format!("could not launch the editor: {e}"))?;
    // Reap the child on a detached thread so a long Hub session doesn't accumulate zombies
    // on unix (the editor otherwise outlives the Hub's attention but not its process table),
    // and say how it ended, so a launch that dies while opening is reported.
    let (tx, exited) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut child = child;
        let code = child.wait().ok().and_then(|s| s.code());
        let _ = tx.send(code);
    });
    let signals = crate::releases::version_key(&install.version) >= crate::releases::version_key(FIRST_SIGNALLING_ENGINE);
    Ok(Launched {
        signal,
        log,
        exited,
        started: std::time::Instant::now(),
        patience: if signals && !via_opener { PATIENCE } else { PATIENCE_OLDER },
        via_opener,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn launch_command_targets_the_editor_and_project() {
        let install = Install { version: "0.3.0".into(), path: PathBuf::from("/opt/floptle/0.3.0") };
        let project = PathBuf::from("/home/ty/games/mygame");
        let cmd = launch_command(&install, &project);
        let args: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        // The project path is always passed as an argument, on every platform.
        assert!(args.iter().any(|a| a == "/home/ty/games/mygame"), "args were {args:?}");
        // On non-macOS the program is the editor binary.
        #[cfg(not(target_os = "macos"))]
        assert!(
            cmd.get_program().to_string_lossy().ends_with(crate::registry::editor_bin_name()),
            "program was {:?}",
            cmd.get_program()
        );
    }

    #[test]
    fn reveal_command_targets_the_path() {
        let p = PathBuf::from("/home/ty/games/mygame");
        let cmd = reveal_command(&p);
        let args: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(args, ["/home/ty/games/mygame"]);
    }

    #[test]
    fn launch_refuses_invalid_install_or_missing_project() {
        let tmp = tempfile::tempdir().unwrap();
        let bad_install = Install { version: "0.1.0".into(), path: tmp.path().join("nope") };
        let project = Project {
            name: "P".into(),
            path: tmp.path().to_path_buf(),
            engine_version: None,
            last_opened: None,
        };
        assert!(launch(&bad_install, &project, &tmp.path().join("logs")).is_err(), "no editor binary");
    }

    /// **The editor's output lands in a file the Hub owns, and the files do not
    /// pile up.** Five are kept, newest first; one over the size cap goes
    /// whatever its age. The launch itself is exercised through a real child —
    /// a shell that writes to both descriptors — so "redirected" is a fact
    /// about the spawned process and not about a `Command` nobody ran.
    #[cfg(unix)]
    #[test]
    fn the_editor_writes_to_a_log_file_and_old_logs_are_pruned() {
        let tmp = tempfile::tempdir().unwrap();
        let logs = tmp.path().join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        // Seven old logs, one of them huge; the newest four small ones survive
        // alongside the file the new launch creates.
        for i in 0..7 {
            let p = logs.join(format!("editor-{}.log", 1_000 + i));
            std::fs::write(&p, "old").unwrap();
            let t = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000 + i);
            std::fs::File::options().write(true).open(&p).unwrap().set_modified(t).unwrap();
        }
        let huge = logs.join("editor-1006.log");
        std::fs::File::create(&huge).unwrap().set_len(MAX_LOG_BYTES + 1).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&huge)
            .unwrap()
            .set_modified(std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_006))
            .unwrap();

        // A fake "editor": a script that prints to both descriptors.
        let install_dir = tmp.path().join("engine");
        std::fs::create_dir_all(&install_dir).unwrap();
        let bin = install_dir.join(crate::registry::editor_bin_name());
        std::fs::write(&bin, "#!/bin/sh\necho out-line\necho err-line >&2\n").unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let install = Install { version: "0.0.0".into(), path: install_dir };
        let project = Project {
            name: "P".into(),
            path: tmp.path().to_path_buf(),
            engine_version: None,
            last_opened: None,
        };
        launch(&install, &project, &logs).expect("launches");
        // The child is reaped on a thread; give it a moment to run.
        std::thread::sleep(std::time::Duration::from_millis(300));

        let mut names: Vec<String> = std::fs::read_dir(&logs)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names.len(), KEEP_LOGS, "{names:?}");
        assert!(!names.contains(&"editor-1006.log".to_string()), "the oversized log survived: {names:?}");
        assert!(!names.contains(&"editor-1000.log".to_string()), "the oldest log survived: {names:?}");
        assert!(names.contains(&"editor-1005.log".to_string()), "a recent log was pruned: {names:?}");
        let newest = names.iter().find(|n| !n.starts_with("editor-100")).expect("the new log");
        let text = std::fs::read_to_string(logs.join(newest)).unwrap();
        assert!(text.contains("out-line") && text.contains("err-line"), "{text:?}");
    }

    /// A fake editor at `version` that runs `script`, and a project to open.
    #[cfg(unix)]
    fn fake_editor(tmp: &Path, version: &str, script: &str) -> (Install, Project) {
        let install_dir = tmp.join("engine");
        std::fs::create_dir_all(&install_dir).unwrap();
        let bin = install_dir.join(crate::registry::editor_bin_name());
        std::fs::write(&bin, format!("#!/bin/sh\n{script}\n")).unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let project = Project { name: "P".into(), path: tmp.to_path_buf(), engine_version: None, last_opened: None };
        (Install { version: version.into(), path: install_dir }, project)
    }

    /// Poll until the answer is not `Opening`, or `secs` pass.
    #[cfg(unix)]
    fn settle(l: &mut Launched, secs: u64) -> OpenState {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(secs);
        loop {
            let s = l.poll();
            if s != OpenState::Opening || std::time::Instant::now() > until {
                return s;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// **"Opening…" lasts until the editor says its project is open, and no
    /// longer.** The editor writes the file the Hub named in its environment;
    /// before that, the launch is still opening however long it takes.
    #[cfg(unix)]
    #[test]
    fn a_launch_is_opening_until_the_editor_signals() {
        let tmp = tempfile::tempdir().unwrap();
        let (install, project) =
            fake_editor(tmp.path(), "0.121.0", &format!("sleep 0.6\n: > \"${OPEN_SIGNAL_ENV}\"\nsleep 5"));
        let mut l = launch(&install, &project, &tmp.path().join("logs")).expect("launches");
        std::thread::sleep(std::time::Duration::from_millis(250));
        assert_eq!(l.poll(), OpenState::Opening, "opened before the editor said so");
        assert_eq!(settle(&mut l, 5), OpenState::Opened);
        assert!(l.started.elapsed() < std::time::Duration::from_secs(4), "waited past the signal");
        assert!(!l.signal.exists(), "the signal file was left behind");
    }

    /// **An editor that dies while opening says so, with what it last printed
    /// and where its log is**, instead of the button quietly coming back.
    #[cfg(unix)]
    #[test]
    fn a_launch_that_dies_while_opening_says_why() {
        let tmp = tempfile::tempdir().unwrap();
        let (install, project) = fake_editor(tmp.path(), "0.121.0", "echo 'error: the scene would not load' >&2\nexit 3");
        let mut l = launch(&install, &project, &tmp.path().join("logs")).expect("launches");
        match settle(&mut l, 5) {
            OpenState::Failed(why) => {
                assert!(why.contains("code 3"), "{why}");
                assert!(why.contains("the scene would not load"), "{why}");
                assert!(why.contains("editor-"), "no log named: {why}");
            }
            other => panic!("a dead launch read as {other:?}"),
        }
    }

    /// **An engine from before the signal is waited on only briefly**: it will
    /// never write the file, and its Open button must not stay grey for minutes.
    #[cfg(unix)]
    #[test]
    fn an_older_engine_is_not_waited_on_for_long() {
        let tmp = tempfile::tempdir().unwrap();
        let (old, project) = fake_editor(tmp.path(), "0.120.1", "sleep 5");
        let l = launch(&old, &project, &tmp.path().join("logs")).expect("launches");
        assert_eq!(l.patience, PATIENCE_OLDER);
        let (new, project) = fake_editor(tmp.path(), "0.120.2", "sleep 5");
        let l = launch(&new, &project, &tmp.path().join("logs")).expect("launches");
        assert_eq!(l.patience, PATIENCE);
    }
}
