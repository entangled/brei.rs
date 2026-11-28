// ~/~ begin <<docs/src/brei.md#brei::src/tasks/exec.rs>>[init]
use std::env;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, SystemTime};
use tempfile::{NamedTempFile, TempPath};
use crate::noodles::task::CancelToken;
use crate::template_strings::Env;
use super::db::TaskDb;
use super::group;
use super::rule::{Rule, Value, Failure};
use super::target::{Target, VarType};
use super::template::substitute;

impl TaskDb {
    fn modified(&self, path: &Path) -> Result<SystemTime, Failure> {
        Ok(fs::metadata(self.root.join(path))?.modified()?)
    }

    pub fn needs_run(&self, rule: &Rule) -> Result<bool, Failure> {
        if rule.target_paths().any(|p| !self.root.join(p).exists()) {
            return Ok(true);
        }
        let targets = rule.target_paths().map(|p| self.modified(p)).collect::<Result<Vec<_>, _>>()?;
        let deps = rule.dependency_paths().map(|p| self.modified(p)).collect::<Result<Vec<_>, _>>()?;
        if targets.iter().any(|t| deps.iter().any(|d| t < d)) {
            return Ok(true);
        }
        let digest = rule.digest();
        let history = self.history.lock().unwrap();
        Ok(rule.target_paths().any(|p| history.get(p) != digest.as_ref()))
    }

    fn remember(&self, rule: &Rule) {
        let mut history = self.history.lock().unwrap();
        for p in rule.target_paths() {
            match rule.digest() {
                Some(digest) => history.insert(p.clone(), digest),
                None => history.remove(p),
            };
        }
    }

    /// Targets of a rule that failed may be written partially, so we forget them, and they are built again next time.
    fn forget(&self, rule: &Rule) {
        let mut history = self.history.lock().unwrap();
        for p in rule.target_paths() {
            history.remove(p);
        }
    }

    // ~/~ begin <<docs/src/brei.md#brei::exec-commands>>[init]
    fn commands(&self, rule: &Rule, script_file: &mut Option<TempPath>) -> Result<Vec<Vec<String>>, Failure> {
        let Some(name) = &rule.runner else {
            let script = rule.script.as_deref().unwrap_or("");
            return script.lines()
                .filter(|line| !line.trim().is_empty())
                .map(|line| shlex::split(line).ok_or_else(|| Failure::InvalidScript(line.to_string())))
                .collect();
        };

        let runner = self.runner(name).ok_or_else(|| Failure::UnknownRunner(name.clone()))?;
        let path: PathBuf = match (&rule.path, &rule.script) {
            (Some(path), _) => self.root.join(path),
            (None, Some(script)) => {
                let mut file = NamedTempFile::new()?;
                file.write_all(script.as_bytes())?;
                // Close the file, so that it can be opened by the runner on any platform.
                let temp = file.into_temp_path();
                let path = temp.to_path_buf();
                *script_file = Some(temp);
                path
            }
            (None, None) => return Err(Failure::InvalidScript(String::new())),
        };

        let mut env = Env::new();
        env.insert("script".into(), path.to_string_lossy().into_owned());
        let args = runner.args.iter()
            .map(|arg| substitute(arg, &env))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(vec![std::iter::once(runner.command.clone()).chain(args).collect()])
    }
    // ~/~ end
    // ~/~ begin <<docs/src/brei.md#brei::exec-execute>>[init]
    pub(super) fn execute(&self, rule: &Rule, input: Option<&str>, cancel: &CancelToken) -> Result<Value, Failure> {
        if !(self.force_run || rule.always_run()) && !self.needs_run(rule)? {
            log::debug!("{} is up to date", rule.note());
            return Ok(Value::Nothing);
        }
        if rule.runner.is_none() && rule.script.is_none() {
            return Ok(Value::Nothing);
        }
        let note = rule.note();
        log::info!(target: "brei::rule", "{note}");

        let mut script_file = None;
        let commands = self.commands(rule, &mut script_file)?;
        let stdin = match &rule.stdin {
            Some(Target::Path(p)) => Some(File::open(self.root.join(p))?),
            _ => None,
        };
        let stdout = match &rule.stdout {
            Some(Target::Path(p)) => Some(File::create(self.root.join(p))?),
            _ => None,
        };
        let capture = matches!(rule.stdout, Some(Target::Variable(..)));

        let mut output = Vec::new();
        for command in &commands {
            let display = command.join(" ");
            let Some(program) = find_program(&command[0]) else {
                self.forget(rule);
                return Err(Failure::Io(format!("can't run `{display}`: command not found")));
            };
            let mut cmd = Command::new(program);
            cmd.args(&command[1..]).current_dir(&self.root).stderr(Stdio::piped());
            cmd.stdin(match &stdin {
                Some(file) => Stdio::from(file.try_clone()?),
                None if input.is_some() => Stdio::piped(),
                None => Stdio::null(),
            });
            cmd.stdout(match &stdout {
                Some(file) => Stdio::from(file.try_clone()?),
                None => Stdio::piped(),
            });
            log::debug!("{note}: running `{display}`");
            match run_command(cmd, &display, input, capture, &note, cancel) {
                Ok(out) => output.extend(out),
                Err(failure) => {
                    self.forget(rule);
                    return Err(failure);
                }
            }
        }
        drop(script_file);

        self.remember(rule);
        if self.needs_run(rule)? {
            return Err(Failure::NotAchieved(rule.creates.clone()));
        }

        let text = String::from_utf8_lossy(&output);
        Ok(match &rule.stdout {
            Some(Target::Variable(_, VarType::List)) =>
                Value::List(text.lines().filter(|l| !l.is_empty()).map(String::from).collect()),
            Some(Target::Variable(_, VarType::Scalar)) => Value::Scalar(text.trim().to_string()),
            _ => Value::Nothing,
        })
    }
    // ~/~ end
}

// ~/~ begin <<docs/src/brei.md#brei::exec-find-program>>[init]
fn find_program(name: &str) -> Option<PathBuf> {
    if name.contains(['/', '\\']) {
        return Some(PathBuf::from(name));
    }
    let mut extensions = vec![String::new()];
    if cfg!(windows) {
        let pathext = env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
        if Path::new(name).extension().is_none() {
            extensions.clear();
        }
        extensions.extend(pathext.split(';').filter(|e| !e.is_empty()).map(str::to_lowercase));
    }
    env::split_paths(&env::var_os("PATH")?)
        .flat_map(|dir| extensions.iter().map(move |ext| dir.join(format!("{name}{ext}"))))
        .find(|path| is_executable(path))
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}
// ~/~ end
// ~/~ begin <<docs/src/brei.md#brei::exec-run-command>>[init]
/// Each forwarded stream gets a number, so that the log can keep a status line for it.
static STREAMS: AtomicU64 = AtomicU64::new(0);

fn forward(mut stream: impl Read + Send + 'static, note: &str) -> thread::JoinHandle<std::io::Result<Vec<u8>>> {
    let note = note.to_string();
    let id = STREAMS.fetch_add(1, Ordering::Relaxed);
    thread::spawn(move || {
        let output = |text: &[u8]| {
            log::info!(target: "brei::output", note = note.as_str(); "{}", String::from_utf8_lossy(text).trim_end());
        };
        let status = |text: &[u8]| {
            log::info!(target: "brei::status", note = note.as_str(), stream = id; "{}", String::from_utf8_lossy(text));
        };
        let mut buffer = [0; 8192];
        // The text after the last `\r` or `\n`, and the text that was drawn before the last `\r`.
        let mut line = Vec::new();
        let mut drawn = Vec::new();
        let mut shown = Vec::new();
        let result = loop {
            let n = match stream.read(&mut buffer) {
                Ok(0) => break Ok(()),
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => break Err(e),
            };
            for &byte in &buffer[..n] {
                match byte {
                    b'\n' => {
                        if !shown.is_empty() {
                            status(b"");
                            shown.clear();
                        }
                        output(if line.is_empty() { &drawn } else { &line });
                        line.clear();
                        drawn.clear();
                    }
                    b'\r' if !line.is_empty() => drawn = std::mem::take(&mut line),
                    b'\r' => {}
                    _ => line.push(byte),
                }
            }
            let current = if line.is_empty() { &drawn } else { &line };
            if *current != shown {
                status(current);
                shown.clone_from(current);
            }
        };
        let last = if line.is_empty() { &drawn } else { &line };
        if !last.is_empty() {
            output(last);
        }
        if !shown.is_empty() {
            status(b"");
        }
        result.map(|_| Vec::new())
    })
}

fn run_command(mut cmd: Command, display: &str, input: Option<&str>, capture: bool, note: &str, cancel: &CancelToken) -> Result<Vec<u8>, Failure> {
    let mut child = group::spawn(&mut cmd).map_err(|e| Failure::Io(format!("can't run `{display}`: {e}")))?;

    let writer = match (child.stdin.take(), input) {
        (Some(mut stdin), Some(data)) => {
            let data = data.as_bytes().to_vec();
            // The command may exit without reading all of its input; that's fine.
            Some(thread::spawn(move || { let _ = stdin.write_all(&data); }))
        }
        _ => None,
    };
    let reader = child.stdout.take().map(|mut stdout| match capture {
        true => thread::spawn(move || {
            let mut buffer = Vec::new();
            stdout.read_to_end(&mut buffer).map(|_| buffer)
        }),
        false => forward(stdout, note),
    });
    let errors = child.stderr.take().map(|stderr| forward(stderr, note));

    let status = loop {
        if let Some(status) = child.try_wait()? {
            group::done(&child);
            break status;
        }
        if cancel.is_cancelled() {
            group::kill(&mut child);
            let _ = child.wait();
            group::done(&child);
            return Err(Failure::Cancelled);
        }
        thread::sleep(Duration::from_millis(10));
    };

    if let Some(writer) = writer {
        let _ = writer.join();
    }
    if let Some(errors) = errors {
        errors.join().expect("reader thread panicked")?;
    }
    let output = match reader {
        Some(reader) => reader.join().expect("reader thread panicked")?,
        None => Vec::new(),
    };
    if !status.success() {
        return Err(Failure::Command { command: display.to_string(), code: status.code() });
    }
    Ok(output)
}
// ~/~ end
// ~/~ end
