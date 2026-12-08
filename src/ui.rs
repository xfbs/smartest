//! What the user sees while tests run: one line per finished test, and on a
//! terminal a status line below them that is redrawn in place.

use std::io::{IsTerminal, Write};
use std::time::{Duration, Instant};

const SPINNER: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
/// A bar cell that is filled by 0 to 8 eighths.
const CELLS: [char; 9] = [' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉', '█'];
const FRAME: Duration = Duration::from_millis(80);
const MAX_BAR: usize = 30;
const MIN_BAR: usize = 8;
const GAUGE: usize = 8;
/// A test that takes at least this long has its duration highlighted.
const SLOW: Duration = Duration::from_secs(10);

pub const BOLD: &str = "1";
pub const DIM: &str = "2";
pub const RED: &str = "1;31";
pub const GREEN: &str = "1;32";
pub const YELLOW: &str = "1;33";
pub const MAGENTA: &str = "1;35";
const CYAN: &str = "36";
const PLAIN_YELLOW: &str = "33";
const PLAIN_GREEN: &str = "32";

#[derive(Clone, Copy)]
pub enum Status {
    Pass,
    Fail,
    Timeout,
    /// Passed, but only after failing first.
    Flaky,
    /// Stopped because the run was interrupted.
    Abort,
}

/// One finished run of a test.
pub struct TestLine<'a> {
    pub status: Status,
    pub binary: &'a str,
    pub name: &'a str,
    pub wall: Duration,
    pub cpu: Duration,
    pub max_rss_kb: u64,
}

/// The state of the run, for the status line.
pub struct Progress {
    /// Share of the work that is done, from 0 to 1.
    pub fraction: f64,
    pub done: usize,
    pub total: usize,
    pub running: usize,
    pub failed: usize,
    /// Cores the running tests are expected to keep busy, and the budget.
    pub cpu: f64,
    pub cpu_budget: f64,
    /// Seconds left.
    pub eta: Option<f64>,
}

pub struct Ui {
    color: bool,
    /// Draw the status line. Only on a terminal.
    live: bool,
    /// Show CPU and memory use on each test line.
    verbose: bool,
    started: Instant,
    /// The status line is on screen and must be wiped before anything else is printed.
    drawn: bool,
}

/// `1m02s`, `12.3s` or `0.41s`.
fn seconds(duration: f64) -> String {
    if duration >= 60.0 {
        format!("{}m{:02}s", duration as u64 / 60, duration as u64 % 60)
    } else if duration >= 10.0 {
        format!("{duration:.1}s")
    } else {
        format!("{duration:.2}s")
    }
}

fn terminal_width() -> usize {
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    let ok = unsafe { libc::ioctl(libc::STDERR_FILENO, libc::TIOCGWINSZ, &mut size) } == 0;
    if ok && size.ws_col > 0 { size.ws_col as usize } else { 80 }
}

impl Ui {
    pub fn new(verbose: bool) -> Self {
        let terminal = std::io::stderr().is_terminal();
        let dumb = std::env::var_os("TERM").is_some_and(|term| term == "dumb");
        let no_color = std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty());
        Ui {
            color: terminal && !dumb && !no_color,
            live: terminal && !dumb,
            verbose,
            started: Instant::now(),
            drawn: false,
        }
    }

    /// `text` in the given SGR style, if colors are on.
    pub fn paint(&self, style: &str, text: &str) -> String {
        if self.color { format!("\x1b[{style}m{text}\x1b[0m") } else { text.to_string() }
    }

    /// Print a line above the status line.
    pub fn line(&mut self, text: &str) {
        let wipe = if std::mem::take(&mut self.drawn) { "\r\x1b[K" } else { "" };
        eprintln!("{wipe}{text}");
    }

    pub fn test(&mut self, test: &TestLine) {
        let (label, style) = match test.status {
            Status::Pass => ("PASS", GREEN),
            Status::Fail => ("FAIL", RED),
            Status::Timeout => ("TIME", RED),
            Status::Flaky => ("FLAKY", YELLOW),
            Status::Abort => ("ABORT", MAGENTA),
        };
        let wall = test.wall.as_secs_f64();
        let time_style = if test.wall >= SLOW { PLAIN_YELLOW } else { DIM };
        let measured = if self.verbose {
            let cores = test.cpu.as_secs_f64() / wall.max(1e-6);
            self.paint(DIM, &format!("  {cores:>4.1} cpu {:>5} MiB", test.max_rss_kb / 1024))
        } else {
            String::new()
        };
        let line = format!(
            "{} {}{measured}  {} {}",
            self.paint(style, &format!("{label:<5}")),
            self.paint(time_style, &format!("{:>6}", seconds(wall))),
            self.paint(DIM, test.binary),
            test.name,
        );
        self.line(&line);
    }

    /// Draw the status line again. Does nothing when not on a terminal.
    pub fn status(&mut self, progress: &Progress) {
        if !self.live {
            return;
        }
        let spinner = SPINNER
            [(self.started.elapsed().as_millis() / FRAME.as_millis()) as usize % SPINNER.len()];
        let fraction = progress.fraction.clamp(0.0, 1.0);

        // What follows the bar, as (text, style). The last ones are the
        // first to go when the terminal is too narrow.
        let mut parts: Vec<(String, &str)> = vec![
            (format!(" {:>3}%", (fraction * 100.0) as u32), BOLD),
            (format!("  {}/{}", progress.done, progress.total), ""),
        ];
        if progress.failed > 0 {
            parts.push((format!("  {} failed", progress.failed), RED));
        }
        if let Some(eta) = progress.eta {
            // Whole seconds: anything finer only flickers.
            parts.push((
                format!("  eta {}", seconds(eta.ceil()).replace(".00s", "s").replace(".0s", "s")),
                "",
            ));
        }
        parts.push((format!("  {} running", progress.running), CYAN));
        let busy = ((progress.cpu / progress.cpu_budget.max(1e-6)).clamp(0.0, 1.0) * GAUGE as f64)
            .round() as usize;
        let gauge = format!("{}{}", "▮".repeat(busy), "▯".repeat(GAUGE - busy));
        parts.push((
            format!("  cpu {gauge} {:.1}/{}", progress.cpu, progress.cpu_budget),
            PLAIN_YELLOW,
        ));

        // One column is left free, so that the cursor never wraps.
        let room = terminal_width().saturating_sub(1);
        let width = |parts: &[(String, &str)]| {
            parts.iter().map(|part| part.0.chars().count()).sum::<usize>()
        };
        while parts.len() > 2 && 2 + MIN_BAR + width(&parts) > room {
            parts.pop();
        }
        let bar = room.saturating_sub(2 + width(&parts)).min(MAX_BAR);

        let eighths = (fraction * (bar * 8) as f64) as usize;
        let mut filled: String = "█".repeat(eighths / 8);
        if !eighths.is_multiple_of(8) {
            filled.push(CELLS[eighths % 8]);
        }
        let empty = "░".repeat(bar.saturating_sub(filled.chars().count()));

        let mut line = format!(
            "\r\x1b[K{} {}{}",
            self.paint(CYAN, &spinner.to_string()),
            self.paint(PLAIN_GREEN, &filled),
            self.paint(DIM, &empty)
        );
        for (text, style) in &parts {
            line.push_str(&if style.is_empty() { text.clone() } else { self.paint(style, text) });
        }
        let mut stderr = std::io::stderr().lock();
        let _ = stderr.write_all(line.as_bytes());
        let _ = stderr.flush();
        self.drawn = true;
    }

    /// Remove the status line.
    pub fn clear(&mut self) {
        if std::mem::take(&mut self.drawn) {
            eprint!("\r\x1b[K");
        }
    }
}
