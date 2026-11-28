// ~/~ begin <<docs/src/main_module.md#src/main.rs>>[init]
use std::io::IsTerminal;
use std::num::NonZeroUsize;
use std::path::Path;
use std::process::ExitCode;
use clap::Parser;
use brei::{default_runners, kill_all, read_program, run, Options};

/// Build one of the configured targets.
#[derive(Parser)]
#[command(name = "brei", disable_version_flag = true)]
struct Args {
    /// Names of the tasks to run, or other targets: files, or variables as `var(name)`.
    targets: Vec<String>,

    /// Brei TOML, YAML or JSON file; use a `[...]` suffix to indicate a section.
    #[arg(short, long)]
    input_file: Option<String>,

    /// Rebuild all dependencies.
    #[arg(short = 'B', long)]
    force_run: bool,

    /// Number of jobs to run at the same time [default: number of CPUs].
    #[arg(short, long)]
    jobs: Option<NonZeroUsize>,

    /// Keep going after a failure, building everything that doesn't depend on it.
    #[arg(short, long)]
    keep_going: bool,

    /// Print the version number and exit.
    #[arg(short, long)]
    version: bool,

    /// Show the default runners and exit.
    #[arg(long)]
    list_runners: bool,

    /// More verbose logging.
    #[arg(long)]
    debug: bool,
}

// ~/~ begin <<docs/src/main_module.md#main-logger>>[init]
struct Logger {
    level: log::LevelFilter,
    color: bool,
    live: bool,
    footer: std::sync::Mutex<Footer>,
}

/// The status lines at the bottom of the terminal, by stream: the note, and the text.
#[derive(Default)]
struct Footer {
    status: std::collections::BTreeMap<u64, (String, String)>,
    drawn: usize,
    last: Option<std::time::Instant>,
}

impl Logger {
    fn paint(&self, code: &str, text: &str) -> String {
        match self.color {
            true => format!("\x1b[{code}m{text}\x1b[0m"),
            false => text.to_string(),
        }
    }

    /// Show text in backticks in bold.
    fn highlight(&self, text: &str) -> String {
        let parts: Vec<&str> = text.split('`').collect();
        if !self.color || parts.len().is_multiple_of(2) {
            return text.to_string();
        }
        parts.iter().enumerate().map(|(i, part)| match i % 2 {
            1 => format!("\x1b[1m`{part}`\x1b[22m"),
            _ => part.to_string(),
        }).collect()
    }

    /// Write a line over the footer, if any, and draw the footer again below it.
    fn draw(&self, footer: &mut Footer, line: Option<&str>) {
        use std::io::Write;
        let mut out = String::new();
        if footer.drawn > 0 {
            out += &format!("\x1b[{}A\x1b[J", footer.drawn);
        }
        if let Some(line) = line {
            out += line;
            out.push('\n');
        }
        let (columns, rows) = terminal_size();
        footer.drawn = 0;
        for (note, text) in footer.status.values().take(rows.saturating_sub(1)) {
            let room = columns.saturating_sub(note.chars().count() + 2);
            let text: String = text.chars().take(room).collect();
            out += &format!("{} {text}\n", self.paint("33", note));
            footer.drawn += 1;
        }
        footer.last = Some(std::time::Instant::now());
        let _ = std::io::stderr().lock().write_all(out.as_bytes());
    }

    fn status(&self, record: &log::Record) {
        let kv = record.key_values();
        let Some(id) = kv.get(log::kv::Key::from_str("stream")).and_then(|v| v.to_u64()) else { return };
        let note = kv.get(log::kv::Key::from_str("note")).map(|v| v.to_string()).unwrap_or_default();
        let text = plain(&record.args().to_string());
        let mut footer = self.footer.lock().unwrap();
        if text.trim().is_empty() {
            if footer.status.remove(&id).is_none() {
                return;
            }
        } else {
            footer.status.insert(id, (note, text));
            if footer.last.is_some_and(|last| last.elapsed() < std::time::Duration::from_millis(50)) {
                return;
            }
        }
        self.draw(&mut footer, None);
    }
}

/// Text without escape sequences and control characters, so that we know how wide it is.
fn plain(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => match chars.next() {
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('\x40'..='\x7e').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    for c in chars.by_ref() {
                        if c == '\x07' || c == '\\' {
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\t' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// The number of columns and rows of the terminal on standard error.
#[cfg(unix)]
fn terminal_size() -> (usize, usize) {
    // SAFETY: `TIOCGWINSZ` only fills in the `winsize` we pass.
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    match unsafe { libc::ioctl(2, libc::TIOCGWINSZ, &mut size) } {
        0 if size.ws_col > 0 && size.ws_row > 0 => (size.ws_col as usize, size.ws_row as usize),
        _ => (80, 24),
    }
}

#[cfg(not(unix))]
fn terminal_size() -> (usize, usize) {
    (80, 24)
}

impl log::Log for Logger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= self.level && metadata.target().starts_with("brei")
    }

    fn log(&self, record: &log::Record) {
        use log::Level;
        if !self.enabled(record.metadata()) {
            return;
        }
        if record.target() == "brei::status" {
            if self.live {
                self.status(record);
            }
            return;
        }
        let message = record.args().to_string();
        let line = match (record.level(), record.target()) {
            (Level::Info, "brei::rule") => self.paint("32", &message),
            (Level::Info, "brei::output") => {
                let note = record.key_values().get(log::kv::Key::from_str("note")).map(|v| v.to_string()).unwrap_or_default();
                format!("{} {message}", self.paint("33", &note))
            }
            (Level::Info, _) => self.highlight(&message),
            (Level::Debug | Level::Trace, _) => self.paint("2", &format!("debug: {message}")),
            (Level::Warn, _) => format!("{} {}", self.paint("33", "warning:"), self.highlight(&message)),
            (Level::Error, _) => format!("{} {}", self.paint("1;31", "error:"), self.highlight(&message)),
        };
        match self.live {
            true => self.draw(&mut self.footer.lock().unwrap(), Some(&line)),
            false => eprintln!("{line}"),
        }
    }

    fn flush(&self) {}
}

fn init_logger(debug: bool) {
    let level = if debug { log::LevelFilter::Debug } else { log::LevelFilter::Info };
    let live = std::io::stderr().is_terminal();
    let color = live && std::env::var_os("NO_COLOR").is_none();
    let logger = Logger { level, color, live, footer: Default::default() };
    if log::set_logger(Box::leak(Box::new(logger))).is_ok() {
        log::set_max_level(level);
    }
}
// ~/~ end
// ~/~ begin <<docs/src/main_module.md#main-run>>[init]
fn list_runners() {
    let runners = default_runners();
    let mut names: Vec<&String> = runners.keys().collect();
    names.sort();
    for name in names {
        let runner = &runners[name];
        println!("{name:10} {} {}", runner.command, runner.args.join(" "));
    }
}

fn main() -> ExitCode {
    let args = Args::parse();
    if args.version {
        println!("Brei {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    if args.list_runners {
        list_runners();
        return ExitCode::SUCCESS;
    }
    init_logger(args.debug);
    let interrupted = ctrlc::set_handler(|| {
        kill_all();
        log::error!("interrupted");
        std::process::exit(130);
    });
    if let Err(e) = interrupted {
        log::warn!("can't handle interrupts: {e}");
    }
    let options = Options { root: ".".into(), jobs: args.jobs, force_run: args.force_run, keep_going: args.keep_going };
    let result = read_program(Path::new("."), args.input_file.as_deref())
        .map_err(|e| e.to_string())
        .and_then(|program| run(program, &args.targets, &options).map_err(|e| e.to_string()));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            log::error!("{msg}");
            ExitCode::FAILURE
        }
    }
}
// ~/~ end
// ~/~ end
