//! cpupig - see how busy your CPU is, and which processes are the pigs.

use std::cmp::Ordering as Cmp;
use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use clap::{Args, Parser, Subcommand};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind, Users};

const PIG: &str = "\u{1F437}";
const VERSION: &str = env!("CARGO_PKG_VERSION");

// ------------------------------------------------------------------ CLI

// NOTES and EXAMPLES appear after `--help` (not `-h`) and in the man page.
const NOTES: &[&str] = &[
    "Per-process CPU is a percentage of one core, as in top, so a process using \
     two whole cores shows 200%. The bar at the top is the whole machine.",
    "CPU use is measured over a short sample, one second by default. Use a \
     longer --sample for a steadier reading. Processes that start and exit \
     within the sample aren't listed.",
    "Pig snouts mark heavy hitters: one for half a core or more, two for \
     about one core, three for about two.",
    "TIME is all the CPU time a process has used since it started, which shows \
     up the pigs that are quiet right now.",
    "On macOS, ordinary users can't read the stats of other users' processes \
     (for example WindowServer). cpupig hides them, says how many it hid and \
     about how much CPU they used, and shows them when run with sudo.",
    "Set NO_COLOR or pass --no-color to turn off colors.",
];

const EXAMPLES: &[(&str, &str)] = &[
    ("cpupig -n 25", "Show the top 25"),
    ("cpupig -g -w", "Group by app, refreshing every 2 seconds"),
    ("cpupig -c", "Also show how busy each core is"),
    ("cpupig -s 10", "Measure over 10 seconds"),
    ("cpupig -t", "Rank by total CPU time used"),
    (
        "cpupig kill 1234",
        "Kill PID 1234 with SIGTERM (asks first)",
    ),
    (
        "cpupig kill Slack -9 -y",
        "SIGKILL every Slack process without asking",
    ),
];

fn after_long_help() -> String {
    let mut out = String::new();
    for note in NOTES {
        let mut line = String::new();
        for word in note.split_whitespace() {
            if !line.is_empty() && line.len() + 1 + word.len() > 79 {
                out += &line;
                out.push('\n');
                line.clear();
            }
            if !line.is_empty() {
                line.push(' ');
            }
            line += word;
        }
        out += &line;
        out += "\n\n";
    }
    out += "Examples:";
    for (cmd, what) in EXAMPLES {
        out += &format!("\n  {cmd:<25} {what}");
    }
    out
}

#[derive(Parser)]
#[command(
    name = "cpupig",
    version,
    about = "Show how busy your CPU is, and the processes hogging it.",
    after_long_help = after_long_help(),
    args_conflicts_with_subcommands = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    #[command(flatten)]
    view: ViewArgs,
}

#[derive(Args)]
struct ViewArgs {
    /// How many pigs to show
    #[arg(short, long, default_value_t = 10)]
    num: usize,
    /// Group processes by app name (e.g. all Chrome helpers together)
    #[arg(short, long)]
    group: bool,
    /// Only show your own processes
    #[arg(short, long)]
    user: bool,
    /// Only show processes whose name contains this text (case-insensitive)
    #[arg(short, long, value_name = "TEXT")]
    filter: Option<String>,
    /// Show how busy each core is
    #[arg(short, long)]
    cores: bool,
    /// Rank by total CPU time used instead of current use
    #[arg(short, long)]
    time: bool,
    /// How long to measure for
    #[arg(short, long, value_name = "SECS", default_value = "1", value_parser = seconds)]
    sample: f64,
    /// Refresh continuously, every SECS seconds
    #[arg(short, long, value_name = "SECS", num_args = 0..=1, default_missing_value = "2",
          value_parser = seconds, conflicts_with = "sample")]
    watch: Option<f64>,
    /// Disable colors
    #[arg(long)]
    no_color: bool,
}

/// A sensible number of seconds: too short a sample is mostly noise.
fn seconds(s: &str) -> Result<f64, String> {
    match s.parse::<f64>() {
        Ok(n) if (0.1..=3600.0).contains(&n) => Ok(n),
        _ => Err("expected a number of seconds from 0.1 to 3600".into()),
    }
}

#[derive(Subcommand)]
enum Command {
    /// Kill a pig by PID or by process/app name (asks first)
    Kill {
        /// PID or name (e.g. "Slack", "node")
        target: String,
        /// Use SIGKILL instead of SIGTERM
        #[arg(short = '9', long)]
        force: bool,
        /// Don't ask for confirmation
        #[arg(short, long)]
        yes: bool,
    },
}

// ------------------------------------------------------------------ formatting

static COLOR: AtomicBool = AtomicBool::new(false);

fn paint(code: &str, s: &str) -> String {
    if COLOR.load(Ordering::Relaxed) {
        format!("\x1b[{code}m{s}\x1b[0m")
    } else {
        s.to_string()
    }
}
fn bold(s: &str) -> String {
    paint("1", s)
}
fn dim(s: &str) -> String {
    paint("2", s)
}
fn red(s: &str) -> String {
    paint("31", s)
}
fn yellow(s: &str) -> String {
    paint("33", s)
}
fn green(s: &str) -> String {
    paint("32", s)
}
fn pink(s: &str) -> String {
    paint("95", s)
}

fn heat(frac: f64, s: &str) -> String {
    if frac >= 0.85 {
        red(s)
    } else if frac >= 0.6 {
        yellow(s)
    } else {
        green(s)
    }
}

/// CPU time, to two units: "0s", "42s", "3m07s", "5h12m", "3d04h".
fn duration(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..60 => format!("{s}s"),
        60..3_600 => format!("{}m{:02}s", s / 60, s % 60),
        3_600..86_400 => format!("{}h{:02}m", s / 3_600, s % 3_600 / 60),
        _ => format!("{}d{:02}h", s / 86_400, s % 86_400 / 3_600),
    }
}

/// Snouts for a percentage of one core. A process stuck on a core measures a
/// little under 100%, so the lines for one and two cores leave some slack.
fn snouts(cpu: f64) -> String {
    PIG.repeat(if cpu >= 190.0 {
        3
    } else if cpu >= 95.0 {
        2
    } else if cpu >= 50.0 {
        1
    } else {
        0
    })
}

fn bar(frac: f64, width: usize) -> String {
    const PARTIALS: [char; 7] = ['▏', '▎', '▍', '▌', '▋', '▊', '▉'];
    let frac = frac.clamp(0.0, 1.0);
    let exact = frac * width as f64;
    let full = exact as usize;
    let mut filled: String = "█".repeat(full);
    let rem = exact - full as f64;
    if full < width && rem >= 1.0 / 7.0 {
        filled.push(PARTIALS[((rem * 7.0) as usize).min(6)]);
    }
    let used = filled.chars().count();
    filled + &dim(&"·".repeat(width - used))
}

fn term_width() -> usize {
    // SAFETY: TIOCGWINSZ only writes into the winsize struct we pass.
    unsafe {
        let mut ws: libc::winsize = std::mem::zeroed();
        if libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) == 0 && ws.ws_col > 0 {
            return ws.ws_col as usize;
        }
    }
    std::env::var("COLUMNS")
        .ok()
        .and_then(|c| c.parse().ok())
        .unwrap_or(100)
}

fn truncate(s: &str, width: usize) -> String {
    if s.chars().count() <= width {
        s.to_string()
    } else {
        s.chars().take(width - 1).collect::<String>() + "…"
    }
}

// ------------------------------------------------------------------ cpu

/// Time a core has spent in each state since boot, in clock ticks.
#[derive(Clone, Copy, Default)]
struct Ticks {
    user: u64,
    system: u64,
    idle: u64,
}

/// How busy a core, or the whole machine, was: fractions of the sample.
#[derive(Clone, Copy, Default)]
struct Load {
    user: f64,
    system: f64,
}

impl Load {
    fn busy(&self) -> f64 {
        self.user + self.system
    }
}

impl Ticks {
    fn since(&self, before: &Ticks) -> Load {
        let diff = |now: u64, then: u64| {
            if cfg!(target_os = "macos") {
                (now as u32).wrapping_sub(then as u32) as f64
            } else {
                // Linux's idle count can step back slightly.
                now.saturating_sub(then) as f64
            }
        };
        let user = diff(self.user, before.user);
        let system = diff(self.system, before.system);
        let total = user + system + diff(self.idle, before.idle);
        if total == 0.0 {
            return Load::default();
        }
        Load {
            user: user / total,
            system: system / total,
        }
    }
}

/// Every core's ticks.
#[cfg(target_os = "macos")]
#[allow(deprecated)] // libc's mach_host_self and mach_task_self
fn core_ticks() -> Vec<Ticks> {
    // SAFETY: on success the kernel hands us an array of `len` integers, laid
    // out as `cores` load structs, which is ours to read and then free.
    unsafe {
        let mut cores: libc::natural_t = 0;
        let mut info: libc::processor_info_array_t = std::ptr::null_mut();
        let mut len: libc::mach_msg_type_number_t = 0;
        let kr = libc::host_processor_info(
            libc::mach_host_self(),
            libc::PROCESSOR_CPU_LOAD_INFO,
            &mut cores,
            &mut info,
            &mut len,
        );
        if kr != libc::KERN_SUCCESS || info.is_null() {
            return Vec::new();
        }
        let loads = std::slice::from_raw_parts(
            info as *const libc::processor_cpu_load_info,
            cores as usize,
        );
        let ticks = loads
            .iter()
            .map(|l| {
                let t = |state: libc::c_int| l.cpu_ticks[state as usize] as u64;
                Ticks {
                    user: t(libc::CPU_STATE_USER) + t(libc::CPU_STATE_NICE),
                    system: t(libc::CPU_STATE_SYSTEM),
                    idle: t(libc::CPU_STATE_IDLE),
                }
            })
            .collect();
        libc::vm_deallocate(
            libc::mach_task_self(),
            info as libc::vm_address_t,
            len as usize * std::mem::size_of::<libc::integer_t>(),
        );
        ticks
    }
}

#[cfg(not(target_os = "macos"))]
fn core_ticks() -> Vec<Ticks> {
    std::fs::read_to_string("/proc/stat")
        .map(|s| parse_proc_stat(&s))
        .unwrap_or_default()
}

/// The cpu0, cpu1, … lines of /proc/stat.
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn parse_proc_stat(text: &str) -> Vec<Ticks> {
    text.lines()
        .filter(|l| {
            l.strip_prefix("cpu")
                .is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()))
        })
        .map(|l| {
            let v: Vec<u64> = l
                .split_whitespace()
                .skip(1)
                .map(|n| n.parse().unwrap_or(0))
                .collect();
            let at = |i: usize| v.get(i).copied().unwrap_or(0);
            // user nice system idle iowait irq softirq steal; guest time is
            // already part of user.
            Ticks {
                user: at(0) + at(1),
                system: at(2) + at(5) + at(6) + at(7),
                idle: at(3) + at(4),
            }
        })
        .collect()
}

/// CPU time a process has used since it started; None if we may not look.
/// sysinfo's per-process CPU reads 0 on recent macOS, so ask the kernel.
#[cfg(target_os = "macos")]
#[allow(deprecated)] // libc's mach_timebase_info
fn cpu_time(pid: u32) -> Option<Duration> {
    // SAFETY: both calls write only into the correctly sized structs we pass.
    unsafe {
        let mut info: libc::proc_taskinfo = std::mem::zeroed();
        let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
        let n = libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTASKINFO,
            0,
            &mut info as *mut _ as *mut libc::c_void,
            size,
        );
        if n != size {
            return None;
        }
        // Task times are in mach absolute-time units.
        let mut tb: libc::mach_timebase_info = std::mem::zeroed();
        libc::mach_timebase_info(&mut tb);
        let units = (info.pti_total_user + info.pti_total_system) as u128;
        let ns = units * tb.numer.max(1) as u128 / tb.denom.max(1) as u128;
        Some(Duration::from_nanos(ns as u64))
    }
}

#[cfg(not(target_os = "macos"))]
fn cpu_time(pid: u32) -> Option<Duration> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // SAFETY: sysconf has no preconditions.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
    Some(Duration::from_secs_f64(parse_pid_stat(&stat)? as f64 / hz))
}

/// utime + stime from /proc/PID/stat. The name, in brackets, can itself hold
/// spaces and brackets, so count fields from the last one.
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn parse_pid_stat(stat: &str) -> Option<u64> {
    let mut fields = stat[stat.rfind(')')? + 1..].split_whitespace().skip(11);
    let utime: u64 = fields.next()?.parse().ok()?;
    let stime: u64 = fields.next()?.parse().ok()?;
    Some(utime + stime)
}

fn load_average() -> Option<[f64; 3]> {
    let mut avg = [0.0; 3];
    // SAFETY: getloadavg writes at most the 3 values we made room for.
    (unsafe { libc::getloadavg(avg.as_mut_ptr(), 3) } == 3).then_some(avg)
}

// ------------------------------------------------------------------ processes

#[derive(Clone)]
struct Proc {
    pid: u32,
    user: String,
    /// The owner's user id, if we could read it.
    uid: Option<u32>,
    /// Percent of one core over the sample.
    cpu: f64,
    /// CPU time used since the process started.
    time: Duration,
    name: String,
    count: usize,
}

fn by_cpu(a: &Proc, b: &Proc) -> Cmp {
    b.cpu
        .total_cmp(&a.cpu)
        .then(b.time.cmp(&a.time))
        .then(a.pid.cmp(&b.pid))
}

fn by_time(a: &Proc, b: &Proc) -> Cmp {
    b.time.cmp(&a.time).then(a.pid.cmp(&b.pid))
}

/// Everything measured over one stretch of time.
struct Sampler {
    sys: System,
    users: Users,
    at: Instant,
    ticks: Vec<Ticks>,
    times: HashMap<u32, Duration>,
    /// How busy each core was over the last sample.
    cores: Vec<Load>,
    /// Percent of one core over the last sample.
    usage: HashMap<u32, f64>,
}

impl Sampler {
    /// Starts the clock.
    fn new() -> Self {
        let mut s = Sampler {
            sys: System::new(),
            users: Users::new_with_refreshed_list(),
            at: Instant::now(),
            ticks: Vec::new(),
            times: HashMap::new(),
            cores: Vec::new(),
            usage: HashMap::new(),
        };
        s.read();
        s
    }

    /// Waits, then works out what was used since the last reading.
    fn measure(&mut self, wait: Duration) {
        std::thread::sleep(wait);
        self.read();
    }

    fn read(&mut self) {
        self.sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing()
                .with_user(UpdateKind::OnlyIfNotSet)
                .with_exe(UpdateKind::OnlyIfNotSet)
                .with_cmd(UpdateKind::OnlyIfNotSet),
        );
        let ticks = core_ticks();
        let now = Instant::now();
        let wall = now.duration_since(self.at).as_secs_f64();
        let times: HashMap<u32, Duration> = self
            .sys
            .processes()
            .iter()
            .filter(|(_, p)| p.thread_kind().is_none()) // skip Linux threads
            .filter_map(|(pid, _)| Some((pid.as_u32(), cpu_time(pid.as_u32())?)))
            .collect();
        self.cores = ticks
            .iter()
            .zip(&self.ticks)
            .map(|(now, then)| now.since(then))
            .collect();
        self.usage = times
            .iter()
            .map(|(pid, time)| {
                // A process that wasn't there before did all its work since.
                let before = self.times.get(pid).copied().unwrap_or_default();
                let used = time.saturating_sub(before).as_secs_f64();
                (*pid, used / wall.max(1e-9) * 100.0)
            })
            .collect();
        self.ticks = ticks;
        self.times = times;
        self.at = now;
    }

    /// The whole machine: the average of its cores.
    fn load(&self) -> Load {
        let n = self.cores.len().max(1) as f64;
        Load {
            user: self.cores.iter().map(|c| c.user).sum::<f64>() / n,
            system: self.cores.iter().map(|c| c.system).sum::<f64>() / n,
        }
    }

    /// Processes macOS won't let us read (other users', without root).
    fn hidden(&self) -> usize {
        self.sys
            .processes()
            .iter()
            .filter(|(pid, p)| p.thread_kind().is_none() && !self.times.contains_key(&pid.as_u32()))
            .count()
    }

    fn processes(&self) -> Vec<Proc> {
        self.sys
            .processes()
            .iter()
            .filter_map(|(pid, p)| {
                let pid = pid.as_u32();
                Some(Proc {
                    pid,
                    user: p
                        .user_id()
                        .and_then(|u| self.users.get_user_by_id(u))
                        .map(|u| u.name().to_string())
                        .unwrap_or_else(|| "?".into()),
                    uid: p.user_id().map(|u| **u),
                    time: *self.times.get(&pid)?,
                    cpu: self.usage.get(&pid).copied().unwrap_or(0.0),
                    name: display_name(p),
                    count: 1,
                })
            })
            .collect()
    }
}

/// A process name can hold anything, including escape sequences and newlines that
/// would redraw the terminal or fake a row. Show those as "?".
fn printable(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

/// Best display name: the executable's file name, unless that looks like a
/// version number (e.g. ~/.local/share/claude/versions/2.1.332), in which case
/// use the first word of argv[0].
fn display_name(p: &sysinfo::Process) -> String {
    let exe = p
        .exe()
        .and_then(|e| e.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.name().to_string_lossy().into_owned());
    let versiony = !exe.is_empty()
        && exe
            .chars()
            .all(|c| c.is_ascii_digit() || c == '.' || c == '-');
    if versiony {
        if let Some(arg0) = p.cmd().first() {
            let arg0 = arg0.to_string_lossy();
            if let Some(word) = arg0.split_whitespace().next() {
                let base = word.rsplit('/').next().unwrap_or(word);
                if !base.is_empty() {
                    return printable(base);
                }
            }
        }
    }
    printable(&exe)
}

/// Fold helper processes into their parent app:
/// "Google Chrome Helper (Renderer)" -> "Google Chrome".
fn app_name(name: &str) -> String {
    let mut n = name.trim();
    if n.ends_with(')') {
        if let Some(i) = n.rfind(" (") {
            n = n[..i].trim_end();
        }
    }
    if let Some(stripped) = n.strip_suffix(" Helper") {
        n = stripped.trim_end();
    }
    n.to_string()
}

fn group(procs: Vec<Proc>) -> Vec<Proc> {
    let mut groups: HashMap<String, Proc> = HashMap::new();
    for p in procs {
        let key = app_name(&p.name);
        groups
            .entry(key.clone())
            .and_modify(|g| {
                g.cpu += p.cpu;
                g.time += p.time;
                g.count += 1;
                if g.user != p.user {
                    g.user = "*".into();
                }
            })
            .or_insert(Proc { name: key, ..p });
    }
    groups.into_values().collect()
}

// ------------------------------------------------------------------ rendering

fn render(args: &ViewArgs, sampler: &Sampler) -> String {
    let cols = term_width();
    let load = sampler.load();
    let busy = load.busy();
    let mut procs = sampler.processes();
    let visible: f64 = procs.iter().map(|p| p.cpu).sum();
    if args.user {
        // Ask the kernel who we are: $USER can be unset or wrong.
        // SAFETY: geteuid has no preconditions.
        let me = unsafe { libc::geteuid() };
        procs.retain(|p| p.uid == Some(me));
    }
    if let Some(f) = &args.filter {
        let f = f.to_lowercase();
        procs.retain(|p| p.name.to_lowercase().contains(&f));
    }
    if args.group {
        procs = group(procs);
    }
    procs.sort_by(if args.time { by_time } else { by_cpu });

    let hidden = sampler.hidden();
    // SAFETY: geteuid has no preconditions.
    let is_root = unsafe { libc::geteuid() } == 0;
    let hint = (cfg!(target_os = "macos") && !is_root && hidden > 0 && !args.user).then(|| {
        // Whatever kept the cores busy that we can't account for.
        let theirs = (busy * sampler.cores.len() as f64 * 100.0 - visible).max(0.0);
        dim(&format!(
            "  {hidden} system processes hidden, using about {theirs:.0}% of a core; run with sudo to include them"
        ))
    });

    let mut out = Vec::new();
    let bw = cols.saturating_sub(40).clamp(10, 50);
    out.push(format!(
        "{} {}",
        bold(&format!("{PIG} cpupig")),
        dim(&format!(" v{VERSION}"))
    ));
    out.push(String::new());
    out.push(format!(
        "  CPU     {}  {}  of {} cores",
        heat(busy, &bar(busy, bw)),
        heat(busy, &bold(&format!("{:.0}%", busy * 100.0))),
        sampler.cores.len(),
    ));
    let mut detail = format!(
        "          user {:.0}%  ·  system {:.0}%",
        load.user * 100.0,
        load.system * 100.0
    );
    if let Some([one, five, fifteen]) = load_average() {
        detail += &format!("  ·  load {one:.2} {five:.2} {fifteen:.2}");
    }
    out.push(dim(&detail));
    out.push(String::new());
    if args.cores {
        out.extend(core_grid(&sampler.cores, cols));
        out.push(String::new());
    }

    let top = &procs[..procs.len().min(args.num)];
    if top.is_empty() {
        out.push("  No processes matched.".into());
        out.extend(hint);
        return out.join("\n");
    }

    let label = if args.group { "apps" } else { "processes" };
    let share = if args.time {
        let total: Duration = top.iter().map(|p| p.time).sum();
        format!("{} of CPU time", duration(total))
    } else {
        format!("{:.0}% of a core", top.iter().map(|p| p.cpu).sum::<f64>())
    };
    out.push(format!(
        "{}{}",
        bold("  The pigs"),
        dim(&format!(
            "  (top {} {label}, {share}, {} {label} total)",
            top.len(),
            procs.len()
        ))
    ));
    out.push(String::new());

    let idcol = if args.group { "PROCS" } else { "PID" };
    let name_w = cols.saturating_sub(54).clamp(12, 36);
    let small_bw = cols.saturating_sub(name_w + 42).clamp(6, 20);
    out.push(dim(&format!(
        "  {:>3}  {idcol:>6}  {:>7}  {:>6}  {:small_bw$}  NAME",
        "#", "CPU", "TIME", ""
    )));
    let size = |p: &Proc| {
        if args.time {
            p.time.as_secs_f64()
        } else {
            p.cpu
        }
    };
    let biggest = size(&top[0]).max(f64::MIN_POSITIVE);
    for (i, p) in top.iter().enumerate() {
        let ident = if args.group {
            format!("×{}", p.count)
        } else {
            p.pid.to_string()
        };
        let cpu = format!("{:>6.1}%", p.cpu);
        let time = format!("{:>6}", duration(p.time));
        let (cpu, time) = if args.time {
            (cpu, bold(&time))
        } else {
            (bold(&cpu), time)
        };
        let line = format!(
            "  {:>3}  {ident:>6}  {cpu}  {time}  {}  {} {}",
            i + 1,
            pink(&bar(size(p) / biggest, small_bw)),
            truncate(&p.name, name_w),
            snouts(p.cpu),
        );
        out.push(line.trim_end().to_string());
    }
    if let Some(h) = hint {
        out.push(String::new());
        out.push(h);
    }
    out.join("\n")
}

/// One small bar per core, in as many columns as fit, numbered downwards.
fn core_grid(cores: &[Load], cols: usize) -> Vec<String> {
    const BAR: usize = 12;
    const CELL: usize = BAR + 13; // number, bar, percentage and gaps
    let across = (cols.saturating_sub(2) / CELL).clamp(1, 4);
    let rows = cores.len().div_ceil(across);
    (0..rows)
        .map(|r| {
            let mut line = String::from("  ");
            for (i, c) in cores.iter().enumerate().skip(r).step_by(rows) {
                let busy = c.busy();
                line += &format!(
                    "{}  {} {:>3.0}%    ",
                    dim(&format!("{i:>3}")),
                    heat(busy, &bar(busy, BAR)),
                    busy * 100.0
                );
            }
            line.trim_end().to_string()
        })
        .collect()
}

// ------------------------------------------------------------------ kill

/// When each of these processes started. With the PID this identifies a
/// process for good: PIDs are reused.
fn start_times(sys: &System, procs: &[Proc]) -> HashMap<u32, u64> {
    procs
        .iter()
        .filter_map(|p| Some((p.pid, sys.process(Pid::from_u32(p.pid))?.start_time())))
        .collect()
}

/// The PIDs that no longer belong to the processes we listed: they exited,
/// and the PID may by now be someone else's.
fn gone_since(procs: &[Proc], started: &HashMap<u32, u64>) -> HashSet<u32> {
    let pids: Vec<Pid> = procs.iter().map(|p| Pid::from_u32(p.pid)).collect();
    let mut sys = System::new();
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&pids),
        true,
        ProcessRefreshKind::nothing(),
    );
    let now = start_times(&sys, procs);
    procs
        .iter()
        .map(|p| p.pid)
        .filter(|pid| now.get(pid) != started.get(pid))
        .collect()
}

fn kill(target: &str, force: bool, yes: bool) -> i32 {
    let mut sampler = Sampler::new();
    sampler.measure(Duration::from_millis(300));
    let me = std::process::id();
    let all = sampler.processes();
    let mut victims: Vec<Proc> = match target.parse::<u32>() {
        Ok(pid) => all.into_iter().filter(|p| p.pid == pid).collect(),
        Err(_) => {
            let t = target.to_lowercase();
            all.into_iter()
                .filter(|p| {
                    p.pid != me
                        && (p.name.to_lowercase() == t || app_name(&p.name).to_lowercase() == t)
                })
                .collect()
        }
    };
    if victims.is_empty() {
        eprintln!("cpupig: no process matching {target:?}");
        return 1;
    }
    victims.sort_by(by_cpu);
    let total: f64 = victims.iter().map(|p| p.cpu).sum();
    let started = start_times(&sampler.sys, &victims);
    let (sig, signame) = if force {
        (libc::SIGKILL, "SIGKILL")
    } else {
        (libc::SIGTERM, "SIGTERM")
    };

    println!(
        "{PIG} About to send {signame} to {} process(es) now using {} of a core:",
        victims.len(),
        bold(&format!("{total:.0}%"))
    );
    for p in victims.iter().take(15) {
        println!(
            "    {:>7}  {:>6.1}%  {:<12} {}",
            p.pid, p.cpu, p.user, p.name
        );
    }
    if victims.len() > 15 {
        println!("{}", dim(&format!("    … and {} more", victims.len() - 15)));
    }

    if !yes {
        print!("Proceed? [y/N] ");
        io::stdout().flush().ok();
        let mut ans = String::new();
        io::stdin().lock().read_line(&mut ans).ok();
        if !matches!(ans.trim().to_lowercase().as_str(), "y" | "yes") {
            println!("Aborted. The pigs live another day.");
            return 1;
        }
    }

    // The answer can take a while to come: only signal what is still there.
    let gone = if yes {
        HashSet::new()
    } else {
        gone_since(&victims, &started)
    };
    let mut failed = 0;
    let mut exited = gone.len();
    for p in victims.iter().filter(|p| !gone.contains(&p.pid)) {
        // SAFETY: kill(2) with a pid and signal number.
        if unsafe { libc::kill(p.pid as libc::pid_t, sig) } != 0 {
            let err = io::Error::last_os_error();
            let why = match err.raw_os_error() {
                Some(libc::ESRCH) => {
                    exited += 1;
                    continue;
                }
                Some(libc::EPERM) => "permission denied".to_string(),
                _ => err.to_string(),
            };
            failed += 1;
            let sudo = if err.raw_os_error() == Some(libc::EPERM) {
                " (try sudo)"
            } else {
                ""
            };
            eprintln!("{}", red(&format!("  {why}: {} {}{sudo}", p.pid, p.name)));
        }
    }
    let done = victims.len() - failed - exited;
    if done > 0 {
        println!("Sent {signame} to {done} process(es).");
    } else {
        println!("Nothing killed.");
    }
    if exited > 0 {
        println!("{exited} process(es) had already exited.");
    }
    if failed > 0 { 1 } else { 0 }
}

// ------------------------------------------------------------------ main

fn main() {
    let cli = Cli::parse();
    COLOR.store(
        io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none() && !cli.view.no_color,
        Ordering::Relaxed,
    );

    if let Some(Command::Kill { target, force, yes }) = &cli.command {
        std::process::exit(kill(target, *force, *yes));
    }

    let args = cli.view;
    let mut sampler = Sampler::new();
    let Some(secs) = args.watch else {
        sampler.measure(Duration::from_secs_f64(args.sample));
        println!("{}", render(&args, &sampler));
        return;
    };
    // Show something soon, then settle into the interval.
    sampler.measure(Duration::from_secs_f64(secs.min(0.5)));
    loop {
        let frame = render(&args, &sampler);
        let footer = dim(&format!("  refreshing every {secs}s · ctrl-c to quit"));
        print!("\x1b[H\x1b[2J{frame}\n\n{footer}\n");
        io::stdout().flush().ok();
        sampler.measure(Duration::from_secs_f64(secs));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Tests that flip the global COLOR flag must not run concurrently.
    static COLOR_LOCK: Mutex<()> = Mutex::new(());

    fn proc(pid: u32, user: &str, cpu: f64, secs: u64, name: &str) -> Proc {
        Proc {
            pid,
            user: user.into(),
            uid: None,
            cpu,
            time: Duration::from_secs(secs),
            name: name.into(),
            count: 1,
        }
    }

    #[test]
    fn durations() {
        let d = |s| duration(Duration::from_secs(s));
        assert_eq!(d(0), "0s");
        assert_eq!(d(59), "59s");
        assert_eq!(d(187), "3m07s");
        assert_eq!(d(5 * 3600 + 12 * 60), "5h12m");
        assert_eq!(d(3 * 86_400 + 4 * 3600 + 59), "3d04h");
    }

    #[test]
    fn snout_thresholds() {
        let count = |cpu| snouts(cpu).chars().count();
        assert_eq!([49.9, 50.0, 99.8, 199.5].map(count), [0, 1, 2, 3]);
    }

    #[test]
    fn seconds_are_checked() {
        assert_eq!(seconds("2.5"), Ok(2.5));
        for bad in ["0", "-1", "nan", "inf", "x"] {
            assert!(seconds(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn bar_has_fixed_width() {
        let _guard = COLOR_LOCK.lock().unwrap();
        COLOR.store(false, Ordering::Relaxed);
        for frac in [0.0, 0.01, 0.33, 0.5, 0.999, 1.0, 1.5, -1.0] {
            assert_eq!(bar(frac, 20).chars().count(), 20, "frac {frac}");
        }
        assert_eq!(bar(1.0, 4), "████");
        assert_eq!(bar(0.0, 4), "····");
        assert_eq!(bar(0.5, 4), "██··");
    }

    #[test]
    fn truncate_names() {
        assert_eq!(truncate("firefox", 10), "firefox");
        assert_eq!(truncate("Google Chrome Helper", 10), "Google Ch…");
        assert_eq!(truncate("Google Chrome Helper", 10).chars().count(), 10);
    }

    #[test]
    fn control_characters_are_replaced() {
        assert_eq!(printable("firefox"), "firefox");
        assert_eq!(printable("Café 🐷"), "Café 🐷");
        assert_eq!(
            printable("zz\x1b[31mEVIL\r\nfake row\x07\u{9b}"),
            "zz?[31mEVIL??fake row??"
        );
    }

    #[test]
    fn app_name_folds_helpers() {
        assert_eq!(app_name("Google Chrome Helper (Renderer)"), "Google Chrome");
        assert_eq!(app_name("Google Chrome Helper"), "Google Chrome");
        assert_eq!(app_name("Codex (Renderer)"), "Codex");
        assert_eq!(app_name("firefox"), "firefox");
        assert_eq!(app_name("node"), "node");
    }

    #[test]
    fn group_sums_by_app() {
        let groups = group(vec![
            proc(1, "eric", 100.0, 10, "Google Chrome"),
            proc(2, "eric", 50.0, 20, "Google Chrome Helper (Renderer)"),
            proc(3, "root", 25.5, 5, "Google Chrome Helper (GPU)"),
            proc(4, "eric", 10.0, 1, "firefox"),
        ]);
        let chrome = groups.iter().find(|g| g.name == "Google Chrome").unwrap();
        assert!((chrome.cpu - 175.5).abs() < 1e-6);
        assert_eq!(chrome.time.as_secs(), 35);
        assert_eq!((chrome.count, chrome.user.as_str()), (3, "*"));
        assert_eq!(groups.len(), 2);
    }

    #[test]
    fn ranks_by_cpu_then_time() {
        let mut v = [
            proc(1, "e", 0.0, 5, "a"),
            proc(2, "e", 9.0, 1, "b"),
            proc(3, "e", 0.0, 50, "c"),
        ];
        v.sort_by(by_cpu);
        assert_eq!(v.each_ref().map(|p| p.pid), [2, 3, 1]);
        v.sort_by(by_time);
        assert_eq!(v.each_ref().map(|p| p.pid), [3, 1, 2]);
    }

    #[test]
    fn load_from_ticks() {
        let a = Ticks {
            user: 100,
            system: 50,
            idle: 850,
        };
        let b = Ticks {
            user: 130,
            system: 60,
            idle: 910,
        };
        let l = b.since(&a);
        assert!((l.user - 0.3).abs() < 1e-9 && (l.system - 0.1).abs() < 1e-9);
        assert_eq!(a.since(&a).busy(), 0.0); // no time passed
        // macOS counters are 32 bits wide and wrap around.
        let near = Ticks {
            user: u32::MAX as u64 - 9,
            ..a
        };
        let wrapped = Ticks { user: 20, ..a };
        assert!((wrapped.since(&near).user - 1.0).abs() < 1e-9 || !cfg!(target_os = "macos"));
    }

    #[test]
    fn measures_a_busy_thread() {
        let mut s = Sampler::new();
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let t = std::thread::spawn(move || {
            while !flag.load(Ordering::Relaxed) {
                std::hint::spin_loop();
            }
        });
        s.measure(Duration::from_millis(600));
        stop.store(true, Ordering::Relaxed);
        t.join().unwrap();
        let me = std::process::id();
        let cpu = s.processes().iter().find(|p| p.pid == me).unwrap().cpu;
        assert!(cpu > 30.0, "expected about 100%, got {cpu}");
        assert!(!s.cores.is_empty());
        let total = s.load();
        assert!(total.busy() > 0.0 && total.busy() <= 1.0 + 1e-9);
    }

    #[test]
    fn parses_linux_proc_files() {
        let t = parse_proc_stat(
            "cpu  9 9 9 9\ncpu0 10 1 5 80 4 2 1 3 7 0\ncpu1 1 0 0 9 0 0 0 0 0 0\nintr 5\n",
        );
        assert_eq!(t.len(), 2);
        assert_eq!((t[0].user, t[0].system, t[0].idle), (11, 11, 84));
        let stat = "42 (a) b (c)) S 1 42 42 0 -1 4194560 100 0 0 0 250 50 0 0 20 0 1";
        assert_eq!(parse_pid_stat(stat), Some(300));
        assert_eq!(parse_pid_stat("garbage"), None);
    }

    #[test]
    fn core_grid_shows_every_core() {
        let _guard = COLOR_LOCK.lock().unwrap();
        COLOR.store(false, Ordering::Relaxed);
        for (n, cols) in [(1, 80), (12, 80), (10, 200), (3, 10)] {
            let text = core_grid(&vec![Load::default(); n], cols).join("\n");
            assert_eq!(text.matches('%').count(), n, "{n} cores, {cols} columns");
        }
    }

    #[test]
    fn heat_thresholds() {
        let _guard = COLOR_LOCK.lock().unwrap();
        COLOR.store(true, Ordering::Relaxed);
        assert!(heat(0.1, "x").contains("[32m"));
        assert!(heat(0.7, "x").contains("[33m"));
        assert!(heat(0.9, "x").contains("[31m"));
        COLOR.store(false, Ordering::Relaxed);
    }

    /// The pages in man/, generated from the CLI definition: cpupig.1 plus one
    /// per subcommand (e.g. cpupig-kill.1). Returns (file name, contents).
    fn man_pages() -> Vec<(String, String)> {
        use clap::CommandFactory;
        use clap_mangen::Man;
        use roff::{Roff, bold, roman};

        fn render(f: impl Fn(&mut Vec<u8>) -> io::Result<()>) -> String {
            let mut buf = Vec::new();
            f(&mut buf).unwrap();
            String::from_utf8(buf).unwrap()
        }

        // Leave the version out so version bumps don't require regenerating,
        // and drop `help`, which would point at a page that doesn't exist.
        let mut cmd = Cli::command().version(None).disable_help_subcommand(true);
        cmd.build();

        // clap_mangen would put after_long_help under a generic EXTRA heading;
        // render NOTES and EXAMPLES as proper sections instead.
        let man = Man::new(cmd.clone());
        let mut main = String::new();
        main += &render(|w| man.render_title(w));
        main += &render(|w| man.render_name_section(w));
        main += &render(|w| man.render_synopsis_section(w));
        main += &render(|w| man.render_description_section(w));
        main += &render(|w| man.render_options_section(w));
        main += &render(|w| man.render_subcommands_section(w));
        let mut roff = Roff::new();
        roff.control("SH", ["NOTES"]);
        for note in NOTES {
            roff.control("PP", []).text([roman(*note)]);
        }
        roff.control("SH", ["EXAMPLES"]);
        for (example, what) in EXAMPLES {
            roff.control("TP", [])
                .text([bold(*example)])
                .text([roman(*what)]);
        }
        main += &roff.render();

        let mut pages = vec![(man.get_filename(), main)];
        for sub in cmd.get_subcommands().filter(|s| !s.is_hide_set()) {
            let man = Man::new(sub.clone());
            pages.push((man.get_filename(), render(|w| man.render(w))));
        }
        pages
    }

    /// Fails if man/ is stale; regenerate with
    /// `CPUPIG_UPDATE_MAN=1 cargo test man_pages` and commit the result.
    #[test]
    fn man_pages_are_up_to_date() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("man");
        let pages = man_pages();
        if std::env::var_os("CPUPIG_UPDATE_MAN").is_some() {
            std::fs::create_dir_all(&dir).unwrap();
            for entry in std::fs::read_dir(&dir).unwrap() {
                std::fs::remove_file(entry.unwrap().path()).unwrap();
            }
            for (name, page) in &pages {
                std::fs::write(dir.join(name), page).unwrap();
            }
        }
        let mut committed: Vec<String> = std::fs::read_dir(&dir)
            .map(|d| {
                d.map(|e| e.unwrap().file_name().into_string().unwrap())
                    .collect()
            })
            .unwrap_or_default();
        committed.sort();
        let mut expected: Vec<String> = pages.iter().map(|(n, _)| n.clone()).collect();
        expected.sort();
        let hint = "run `CPUPIG_UPDATE_MAN=1 cargo test man_pages` and commit man/";
        assert_eq!(committed, expected, "man/ has the wrong files; {hint}");
        for (name, page) in &pages {
            let on_disk = std::fs::read_to_string(dir.join(name)).unwrap();
            assert!(on_disk == *page, "man/{name} is out of date; {hint}");
        }
    }
}
