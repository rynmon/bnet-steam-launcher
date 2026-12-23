//! `bnet-launcher run`: what a Steam shortcut runs when you press Play.
//!
//! Steam only shows "In-game" while the process it launched is alive, and the overlay/Steam Input
//! only attach to processes descended from that launch. Sending `--exec="launch <code>"` to an
//! already-running Battle.net returns immediately and the game starts outside Steam's launch, so
//! both break. Instead this (re)starts Battle.net itself, so the game becomes a descendant of the
//! Steam launch, sends the launch command, waits for the game, and stays alive until it exits.
//! Battle.net is then closed so Steam clears the in-game status.
//!
//! Until the game is up, a status screen says what's going on (see `status`), and `flow` decides
//! when to send the launch command and when to give up.
//!
//! On Linux the shortcut's target is Battle.net.exe under Proton, and the launch options end in
//! `-- %command%`: the Proton command Steam built is run from here, and the launch command is sent
//! with a direct `proton run` call (re-running Steam's whole container chain can start a second,
//! separate Wine session that never reaches the running Battle.net).

use std::fs::File;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::bnet;
use crate::flow::{Flow, GaveUp, Phase, Seen, Timing};
use crate::procs::{self, Proc};
use crate::status::{Button, Screen, Status};

#[derive(clap::Args, Debug, Clone)]
pub struct RunArgs {
    /// Battle.net launch code, e.g. WoWF.
    #[arg(long)]
    pub code: String,
    /// Game process name (with or without .exe). Repeatable.
    #[arg(long = "process")]
    pub processes: Vec<String>,
    /// Game install folder (Windows path, as Battle.net stores it). Any program started from it
    /// counts as the game, so a wrong or changed process name can't cause repeated launches.
    /// Repeatable.
    #[arg(long = "game-dir")]
    pub game_dirs: Vec<String>,
    /// Windows: full path to Battle.net.exe (auto-detected when omitted).
    #[arg(long)]
    pub bnet_exe: Option<PathBuf>,
    /// Max seconds to wait for Battle.net before sending the launch command anyway [Windows 20, Linux 30].
    #[arg(long)]
    pub bnet_max_wait: Option<u64>,
    /// Seconds to wait after Battle.net's main window appears [3; 8 after its process if its
    /// windows can't be seen on Linux].
    #[arg(long)]
    pub settle_delay: Option<u64>,
    /// Resend the launch command every this-many seconds until the game appears.
    #[arg(long, default_value_t = 10)]
    pub retry_after: u64,
    /// Give up if the game hasn't appeared after this many seconds, not counting time spent
    /// signing in or updating.
    #[arg(long, default_value_t = 120)]
    pub startup_wait: u64,
    /// After the game exits, watch this many seconds for it to come back (self-restart after a
    /// patch). 0 disables.
    #[arg(long, default_value_t = 10)]
    pub relaunch_grace: u64,
    /// Don't show an error popup/notification when the launch fails.
    #[arg(long)]
    pub no_popup: bool,
    /// Don't show the status screen while the game starts.
    #[arg(long)]
    pub no_status: bool,
    /// Linux: the command Steam built for this shortcut (`-- %command%`).
    #[arg(last = true)]
    pub command: Vec<String>,
}

// --- Logging ----------------------------------------------------------------------------------

static LOG: Mutex<Option<File>> = Mutex::new(None);

pub fn log(msg: &str) {
    let line = format!("[{}] {msg}\n", crate::time::hms());
    if let Ok(mut f) = LOG.lock()
        && let Some(f) = f.as_mut()
    {
        let _ = f.write_all(line.as_bytes());
        let _ = f.flush();
    }
    eprint!("{line}");
}

fn run_dir() -> PathBuf {
    if cfg!(windows) {
        std::env::temp_dir()
    } else {
        std::env::var_os("XDG_RUNTIME_DIR").map_or_else(|| PathBuf::from("/tmp"), PathBuf::from)
    }
}

pub fn log_path() -> PathBuf {
    run_dir().join(format!("{}.log", crate::EXE_STEM))
}

// --- Cleanup ----------------------------------------------------------------------------------

/// What has to be undone on exit. Kept global so a Stop from Steam (SIGTERM on Linux) can run it.
struct Cleanup {
    lock: PathBuf,
    started_bnet: bool,
    wineprefix: Option<PathBuf>,
    wineserver: Option<PathBuf>,
}

static CLEANUP: Mutex<Option<Cleanup>> = Mutex::new(None);

fn set_started_bnet() {
    if let Ok(mut c) = CLEANUP.lock()
        && let Some(c) = c.as_mut()
    {
        c.started_bnet = true;
    }
}

/// Runs once; later calls do nothing, except wait for the first to finish (a Stop from Steam
/// arriving meanwhile mustn't exit halfway through it).
fn cleanup() {
    let Ok(mut guard) = CLEANUP.lock() else {
        return;
    };
    let Some(c) = guard.take() else {
        return;
    };
    // Battle.net is only closed if this run started it: when the game was already running, the
    // Battle.net session belongs to whoever started it.
    if c.started_bnet {
        stop_bnet(c.wineprefix.as_deref(), c.wineserver.as_deref());
    }
    let _ = std::fs::remove_file(&c.lock);
}

// --- Finding the game -------------------------------------------------------------------------

struct GameMatcher {
    names: Vec<String>,
    dirs: Vec<String>,
}

/// Programs in a game's folder that aren't the game.
const NOT_THE_GAME: &[&str] = &[
    "launcher",
    "blizzarderror",
    "crash",
    "werfault",
    "battle.net",
    "uninstall",
    "setup",
];

fn dir_prefix(dir: &str) -> String {
    let dir = procs::normalize(dir.trim_end_matches(['/', '\\']));
    format!("{dir}/")
}

/// Blizzard's folders for versions of one game installed side by side: `_retail_`, `_classic_`.
fn is_version_dir(name: &str) -> bool {
    name.len() > 2 && name.starts_with('_') && name.ends_with('_')
}

impl GameMatcher {
    fn new(args: &RunArgs) -> Self {
        GameMatcher {
            names: args.processes.iter().map(|p| procs::exe_name(p)).collect(),
            dirs: args.game_dirs.iter().map(|d| dir_prefix(d)).collect(),
        }
    }

    /// Adds a folder the game is in now, which may have moved (or a second version of it been
    /// installed) since the shortcut was made.
    fn add_dir(&mut self, dir: &str) {
        let dir = dir_prefix(dir);
        if !self.dirs.contains(&dir) {
            self.dirs.push(dir);
        }
    }

    /// Whether this is in the folder of another version of the game: `World of Warcraft/_retail_`
    /// when the game is in `World of Warcraft/_forever_`. Those share their exe's name.
    fn other_version(&self, path: &str) -> bool {
        self.dirs.iter().any(|d| {
            let d = d.trim_end_matches('/');
            d.rsplit_once('/').is_some_and(|(parent, version)| {
                is_version_dir(version)
                    && path
                        .strip_prefix(parent)
                        .and_then(|p| p.strip_prefix('/'))
                        .and_then(|p| p.split_once('/'))
                        .is_some_and(|(other, _)| is_version_dir(other))
            })
        })
    }

    fn is_empty(&self) -> bool {
        self.names.is_empty() && self.dirs.is_empty()
    }

    fn is_game(&self, p: &Proc) -> bool {
        let named = self.names.contains(&p.name);
        let Some(path) = &p.path else {
            return named;
        };
        if self.dirs.iter().any(|d| path.starts_with(d)) {
            return named || !NOT_THE_GAME.iter().any(|n| p.name.contains(n));
        }
        named && !self.other_version(path)
    }

    fn find(&self) -> Option<Proc> {
        procs::snapshot().into_iter().find(|p| self.is_game(p))
    }

    fn describe(&self) -> String {
        let mut parts = Vec::new();
        if !self.names.is_empty() {
            parts.push(self.names.join(" / "));
        }
        if !self.dirs.is_empty() {
            parts.push(format!("anything in {}", self.dirs.join(" or ")));
        }
        parts.join(", or ")
    }
}

fn bnet_pids() -> Vec<u32> {
    procs::snapshot()
        .into_iter()
        .filter(|p| p.name == "battle.net.exe")
        .map(|p| p.pid)
        .collect()
}

/// Closes every Battle.net process (Linux: politely first, then by force, then the whole Wine
/// session as a last resort, which guarantees Steam's tracked launch actually ends).
fn stop_bnet(wineprefix: Option<&std::path::Path>, wineserver: Option<&std::path::Path>) {
    let pids = bnet_pids();
    if !pids.is_empty() {
        procs::stop(&pids, false);
    }
    let deadline = Instant::now() + Duration::from_secs(if cfg!(windows) { 5 } else { 2 });
    while !bnet_pids().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(250));
    }
    let left = bnet_pids();
    if !left.is_empty() {
        procs::stop(&left, true);
    }
    if let (Some(prefix), Some(ws)) = (wineprefix, wineserver)
        && prefix.is_dir()
    {
        let _ = std::process::Command::new(ws)
            .arg("-k")
            .env("WINEPREFIX", prefix)
            .status();
    }
}

// --- Platform pieces --------------------------------------------------------------------------

/// How Battle.net is started and given the launch command on this platform.
struct Launch {
    /// Windows: Battle.net.exe. Linux: the target exe path from Steam's command.
    bnet_exe: PathBuf,
    /// Linux: Steam's full command, and the Proton binary pulled out of it.
    command: Vec<String>,
    proton: Option<PathBuf>,
}

impl Launch {
    #[cfg(windows)]
    fn new(args: &RunArgs) -> anyhow::Result<Self> {
        let bnet_exe = match &args.bnet_exe {
            Some(p) if p.is_file() => p.clone(),
            Some(p) => anyhow::bail!(
                "Battle.net not found at the path given in --bnet-exe: {}",
                p.display()
            ),
            None => crate::bnet::find_bnet()
                .into_iter()
                .next()
                .map(|e| e.bnet_exe)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "Could not find Battle.net.exe. Pass its full path with --bnet-exe."
                    )
                })?,
        };
        log(&format!("Battle.net: {}", bnet_exe.display()));
        Ok(Launch {
            bnet_exe,
            command: Vec::new(),
            proton: None,
        })
    }

    #[cfg(not(windows))]
    fn new(args: &RunArgs) -> anyhow::Result<Self> {
        if args.command.is_empty() {
            anyhow::bail!("No command received - Launch Options must end with -- %command%");
        }
        log(&format!("Base command: {}", args.command.join(" ")));
        let bnet_exe = PathBuf::from(args.command.last().expect("not empty"));
        let proton = args
            .command
            .iter()
            .find(|a| a.ends_with("/proton"))
            .map(PathBuf::from)
            .filter(|p| p.is_file());
        match &proton {
            Some(p) => {
                log(&format!("Proton binary: {}", p.display()));
                log(&format!("Target exe: {}", bnet_exe.display()));
            }
            None => log(
                "Could not identify the Proton binary from the base command - will fall back to resending the full command",
            ),
        }
        Ok(Launch {
            bnet_exe,
            command: args.command.clone(),
            proton,
        })
    }

    /// Linux: the Wine prefix root is everything before "/drive_c/" in the target exe path.
    fn wineprefix(&self) -> Option<PathBuf> {
        let s = self.bnet_exe.to_string_lossy();
        s.find("/drive_c/").map(|i| PathBuf::from(&s[..i]))
    }

    /// Linux: Proton's own wineserver (files/bin on current builds, dist/bin on old ones), else PATH.
    fn wineserver(&self) -> Option<PathBuf> {
        if cfg!(windows) {
            return None;
        }
        let from_proton = self
            .proton
            .as_ref()
            .and_then(|p| p.parent())
            .and_then(|dir| {
                ["files/bin/wineserver", "dist/bin/wineserver"]
                    .iter()
                    .map(|c| dir.join(c))
                    .find(|c| c.is_file())
            });
        from_proton.or_else(|| {
            std::env::var_os("PATH").and_then(|path| {
                std::env::split_paths(&path)
                    .map(|d| d.join("wineserver"))
                    .find(|c| c.is_file())
            })
        })
    }

    fn start_bnet(&self) -> anyhow::Result<Option<std::process::Child>> {
        let mut cmd = if cfg!(windows) {
            std::process::Command::new(&self.bnet_exe)
        } else {
            let mut c = std::process::Command::new(&self.command[0]);
            c.args(&self.command[1..]);
            c
        };
        Ok(Some(cmd.spawn()?))
    }

    fn send_launch(&self, code: &str) {
        let mut cmd;
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd = std::process::Command::new(&self.bnet_exe);
            // Exactly the form Battle.net documents: --exec="launch <code>".
            cmd.raw_arg(format!("--exec=\"launch {code}\""));
        }
        #[cfg(not(windows))]
        {
            match &self.proton {
                Some(proton) => {
                    cmd = std::process::Command::new(proton);
                    cmd.arg("run").arg(&self.bnet_exe);
                }
                None => {
                    cmd = std::process::Command::new(&self.command[0]);
                    cmd.args(&self.command[1..]);
                }
            }
            cmd.arg(format!("--exec=launch {code}"));
        }
        match cmd.spawn() {
            // Reaped in the background so it never blocks the wait loop.
            Ok(mut child) => {
                std::thread::spawn(move || child.wait());
            }
            Err(e) => log(&format!("Could not send the launch command: {e}")),
        }
    }

    /// Battle.net's record of installed games, for where the game is and how its update is doing.
    fn product_db(&self) -> Option<PathBuf> {
        if cfg!(windows) {
            Some(bnet::product_db_path(None))
        } else {
            Some(bnet::product_db_path(Some(&self.wineprefix()?)))
        }
    }
}

// --- The run itself ---------------------------------------------------------------------------

/// The run that holds the lock: its PID, and the launch code of its game.
#[derive(Debug, PartialEq)]
struct Holder {
    pid: u32,
    code: Option<String>,
}

/// Claims the lock file for a game, or returns the run that holds it. Creating the file only if
/// it doesn't exist makes checking and claiming one step, so two runs started at the same moment
/// can't both get through. A lock left by a hard-killed run (its PID gone, or reused by some
/// other program) is cleared and claimed. If the lock can't be written at all, the run goes ahead
/// unguarded rather than failing.
fn take_lock(lock: &std::path::Path, code: &str) -> Result<(), Holder> {
    for _ in 0..3 {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(lock)
        {
            Ok(mut f) => {
                let _ = write!(f, "{}\n{code}", std::process::id());
                return Ok(());
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let text = std::fs::read_to_string(lock).unwrap_or_default();
                let mut lines = text.lines();
                let holder = lines.next().and_then(|t| t.trim().parse::<u32>().ok());
                if let Some(pid) = holder
                    && pid != std::process::id()
                    && procs::pid_mentions(pid, crate::EXE_STEM)
                {
                    return Err(Holder {
                        pid,
                        code: lines.next().map(str::to_string),
                    });
                }
                // Stale, or still being written by a run that started a moment ago: give that
                // run a moment, then treat the lock as stale.
                if holder.is_none() {
                    std::thread::sleep(Duration::from_millis(200));
                    if std::fs::read_to_string(lock).is_ok_and(|t| !t.trim().is_empty()) {
                        continue;
                    }
                }
                let _ = std::fs::remove_file(lock);
            }
            Err(_) => return Ok(()),
        }
    }
    Ok(())
}

pub fn run(args: RunArgs) -> i32 {
    let dir = run_dir();
    let log_file = log_path();
    let lock = dir.join(format!("{}.lock", crate::EXE_STEM));

    // Single-instance guard: if another run is going (Play pressed twice), exit before touching
    // the log so the second run can't rotate away the one the first is still writing.
    if let Err(Holder { pid, code }) = take_lock(&lock, &args.code) {
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&log_file)
        {
            let _ = writeln!(
                f,
                "[{}] Another instance (PID {pid}) is already running - exiting",
                crate::time::hms()
            );
        }
        // Play pressed twice needs no answer, but a different game does: nothing else would say
        // why it isn't starting.
        if let Some(code) = code
            && !code.eq_ignore_ascii_case(&args.code)
            && !args.no_popup
        {
            let (game, running) = (game_name(&args.code), game_name(&code));
            let screen = Screen {
                headline: format!("{running} is still open"),
                detail: format!("Quit it first, then press Play on {game} again."),
                game,
                buttons: vec![Button::Close],
                ..Default::default()
            };
            let mut status = Status::new(!args.no_status);
            if status.ask(&screen, UNANSWERED).is_none() {
                show_error(&format!("{}. {}", screen.headline, screen.detail));
            }
        }
        return 1;
    }

    // Keep the previous run's log, so pressing Play again after a failure doesn't erase why.
    let _ = std::fs::rename(&log_file, dir.join(format!("{}.prev.log", crate::EXE_STEM)));
    if let Ok(f) = File::create(&log_file) {
        *LOG.lock().unwrap() = Some(f);
    }
    log(&format!(
        "=== {} {} run: {} ===",
        crate::EXE_STEM,
        env!("CARGO_PKG_VERSION"),
        std::env::args().collect::<Vec<_>>().join(" ")
    ));

    *CLEANUP.lock().unwrap() = Some(Cleanup {
        lock,
        started_bnet: false,
        wineprefix: None,
        wineserver: None,
    });

    // Steam's Stop button (SIGTERM on Linux) or a closed terminal: clean up, then exit.
    let _ = ctrlc::set_handler(|| {
        log("Stopped - cleaning up");
        cleanup();
        std::process::exit(143);
    });

    let game = game_name(&args.code);
    let mut status = Status::new(!args.no_status);
    let mut session = None;
    let (code, failure) = loop {
        let (code, headline, msg) = match launch_and_wait(&args, &game, &mut session, &mut status) {
            Ok(()) => break (0, None),
            Err(Failure::Cancelled) => {
                log("Cancelled");
                break (0, None);
            }
            Err(Failure::GaveUp(headline, msg)) => (2, headline, msg),
            Err(Failure::Error(e)) => (
                1,
                "Battle.net didn't start".to_string(),
                format!("ERROR: {e:#}"),
            ),
        };
        log(&format!("{headline}. {msg}"));
        if args.no_popup {
            break (code, None);
        }
        let screen = Screen {
            game: game.clone(),
            headline: headline.clone(),
            detail: msg.clone(),
            buttons: vec![Button::Retry, Button::Close],
            ..Default::default()
        };
        // Battle.net is left open meanwhile, so an update it's busy with carries on.
        match status.ask(&screen, UNANSWERED) {
            Some(Button::Retry) => log("Trying again"),
            Some(_) => break (code, None),
            None => break (code, Some(format!("{headline}.\n\n{msg}"))),
        }
    };
    status.close();
    cleanup();
    // Once Battle.net is closed, Steam's launch chain ends (Linux); wait for it briefly so Steam
    // sees a clean exit.
    if let Some(mut child) = session.and_then(|s: Session| s.bnet_child) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while code == 0 && Instant::now() < deadline {
            if matches!(child.try_wait(), Ok(Some(_)) | Err(_)) {
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    // After cleanup, so Battle.net is already closed while the message is up.
    if let Some(msg) = failure {
        show_error(&msg);
    }
    log(&format!("Exit code {code}"));
    code
}

/// How long a message that needs an answer stays up. Until then Steam shows the game as running.
const UNANSWERED: Duration = Duration::from_secs(10 * 60);

fn game_name(code: &str) -> String {
    bnet::catalog()
        .into_iter()
        .find(|g| g.code.eq_ignore_ascii_case(code))
        .map_or_else(|| code.to_string(), |g| g.name)
}

enum Failure {
    Cancelled,
    /// What went wrong in a few words, and what to do about it.
    GaveUp(String, String),
    Error(anyhow::Error),
}

impl From<anyhow::Error> for Failure {
    fn from(e: anyhow::Error) -> Self {
        Failure::Error(e)
    }
}

/// What's kept when the player tries again.
struct Session {
    launch: Launch,
    bnet_child: Option<std::process::Child>,
}

fn launch_and_wait(
    args: &RunArgs,
    game: &str,
    session: &mut Option<Session>,
    status: &mut Status,
) -> Result<(), Failure> {
    let mut matcher = GameMatcher::new(args);
    if matcher.is_empty() {
        return Err(anyhow::anyhow!(
            "Give the game's --process name or --game-dir, e.g. --code WoWF --process Wow"
        )
        .into());
    }
    let session = match session {
        Some(s) => s,
        None => {
            let launch = Launch::new(args)?;
            if let Ok(mut c) = CLEANUP.lock()
                && let Some(c) = c.as_mut()
            {
                c.wineprefix = launch.wineprefix();
                c.wineserver = launch.wineserver();
                if !cfg!(windows) {
                    match &c.wineserver {
                        Some(ws) => log(&format!("wineserver: {}", ws.display())),
                        None => log(
                            "No wineserver found - the last-resort Wine session teardown on exit will be skipped",
                        ),
                    }
                }
            }
            session.insert(Session {
                launch,
                bnet_child: None,
            })
        }
    };
    let product_db = session.launch.product_db();
    let installs = || {
        product_db
            .as_deref()
            .map(|db| bnet::installs_for(&args.code, db))
            .unwrap_or_default()
    };
    for install in installs() {
        matcher.add_dir(&install.game_dir());
    }
    log(&format!(
        "Launch code: {} | Game: {}",
        args.code,
        matcher.describe()
    ));

    // If the game is already running (started by hand, or Play pressed again), leave Battle.net
    // alone and just track the running game.
    let mut g = match matcher.find() {
        Some(g) => {
            log(&format!(
                "Game already running ({} PID {}) - skipping Battle.net restart",
                g.name, g.pid
            ));
            g
        }
        None => start_game(args, game, session, &mut matcher, &installs, status)?,
    };
    status.close();

    // Stay alive until the game exits so Steam keeps the in-game status. If it comes back within
    // relaunch_grace seconds (self-restart after a patch, launcher stub handoff), keep waiting on
    // the new process instead of closing Battle.net under it.
    loop {
        log(&format!(
            "Game running ({} PID {}), waiting for exit",
            g.name, g.pid
        ));
        procs::wait_exit(g.pid);
        log("Game exited");
        let deadline = Instant::now() + Duration::from_secs(args.relaunch_grace);
        let mut back = None;
        while back.is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(500));
            back = matcher.find();
        }
        match back {
            Some(b) => {
                log(&format!("Game came back as {} PID {}", b.name, b.pid));
                g = b;
            }
            None => return Ok(()),
        }
    }
}

/// Starts Battle.net and has it launch the game, telling the player what's going on. Returns the
/// game once it's running.
fn start_game(
    args: &RunArgs,
    game: &str,
    session: &mut Session,
    matcher: &mut GameMatcher,
    installs: &dyn Fn() -> Vec<bnet::Install>,
    status: &mut Status,
) -> Result<Proc, Failure> {
    let mut phase = Phase::StartingBnet;
    status.show(&screen(game, phase));

    // Restart Battle.net from here so the game becomes a descendant of the Steam launch. When
    // trying again, the one started from here may still be up.
    let ours = session.bnet_child.is_some() && !bnet_pids().is_empty();
    if !ours {
        let wine_session = !cfg!(windows) && procs::any_named(&["wineserver"]);
        if wine_session || !bnet_pids().is_empty() {
            stop_bnet(
                session.launch.wineprefix().as_deref(),
                session.launch.wineserver().as_deref(),
            );
            if !cfg!(windows) {
                std::thread::sleep(Duration::from_secs(2));
            }
        }
        set_started_bnet();
        session.bnet_child = session
            .launch
            .start_bnet()
            .map_err(|e| anyhow::anyhow!("Could not start Battle.net: {e}"))?;
    }

    let secs = Duration::from_secs;
    let (max_wait, blind) = if cfg!(windows) { (20, 3) } else { (30, 8) };
    let mut flow = Flow::new(Timing {
        bnet_max_wait: secs(args.bnet_max_wait.unwrap_or(max_wait)),
        settle: secs(args.settle_delay.unwrap_or(3)),
        settle_blind: secs(args.settle_delay.unwrap_or(blind)),
        retry_after: secs(args.retry_after.max(1)),
        startup_wait: secs(args.startup_wait),
    });
    let started = Instant::now();
    let mut windows = procs::BnetWindows::default();
    let mut update = None;
    let mut update_read: Option<Instant> = None;
    let mut hidden = false;
    let mut bnet_gone: Option<Instant> = None;
    let mut commands = 0;
    loop {
        if let Some(g) = matcher.find() {
            return Ok(g);
        }
        if update_read.is_none_or(|t| t.elapsed() >= secs(2)) {
            update_read = Some(Instant::now());
            let found = installs();
            for install in &found {
                matcher.add_dir(&install.game_dir());
            }
            update = found
                .iter()
                .find_map(|i| i.state.as_ref().and_then(bnet::ProductState::update));
        }
        let pids = bnet_pids();
        let seen = Seen {
            bnet: !pids.is_empty(),
            windows: windows.look(&pids),
            // Its records can be old until Battle.net is up and has checked for itself.
            update: update.filter(|_| !pids.is_empty()),
        };
        let step = flow.tick(started.elapsed(), &seen);
        if std::mem::discriminant(&step.phase) != std::mem::discriminant(&phase) {
            log(&format!(
                "{:?} after {:.1}s",
                step.phase,
                started.elapsed().as_secs_f32()
            ));
        }
        phase = step.phase;
        if let Some(why) = step.gave_up {
            let (headline, msg) = explain(why, game, args);
            return Err(Failure::GaveUp(headline, msg));
        }
        if step.send {
            commands += 1;
            log(&format!("Sending launch command ({commands})"));
            session.launch.send_launch(&args.code);
            windows.command_sent();
        }

        if hidden {
            // Closing the Battle.net they asked to see means they're done, not that it should be
            // opened again. It does close for a moment when it updates itself.
            if seen.bnet {
                bnet_gone = None;
            } else if bnet_gone.get_or_insert_with(Instant::now).elapsed() > secs(20) {
                log("Battle.net was closed");
                return Err(Failure::Cancelled);
            }
        } else {
            status.show(&screen(game, phase));
        }
        // Buttons are answered quickly; everything else is looked at once a second.
        let next = Instant::now() + secs(1);
        while Instant::now() < next {
            match status.pressed() {
                Some(Button::Show) => {
                    log("Showing Battle.net");
                    status.close();
                    hidden = true;
                    windows.bring_up(&bnet_pids());
                }
                Some(_) => return Err(Failure::Cancelled),
                None => {}
            }
            // Only with the status screen up: its Show Battle.net button is the way back.
            if status.is_open() {
                windows.keep_down(&pids);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// What the status screen says at each point.
fn screen(game: &str, phase: Phase) -> Screen {
    let (headline, detail, progress, buttons) = match phase {
        Phase::StartingBnet => (
            "Starting Battle.net".to_string(),
            "This can take a moment.".to_string(),
            None,
            vec![Button::Cancel],
        ),
        Phase::SignIn => (
            "Sign in to Battle.net".to_string(),
            "The game starts by itself once you're signed in.".to_string(),
            None,
            vec![Button::Show, Button::Cancel],
        ),
        Phase::Updating(p) => (
            format!("Updating {game}"),
            match p {
                Some(p) => format!(
                    "{:.0}% done. The game starts by itself when it's finished.",
                    (p * 100.0).floor()
                ),
                None => "The game starts by itself when it's finished.".to_string(),
            },
            p,
            vec![Button::Show, Button::Cancel],
        ),
        Phase::StartingGame => (
            format!("Starting {game}"),
            "Waiting for Battle.net to open the game.".to_string(),
            None,
            vec![Button::Show, Button::Cancel],
        ),
    };
    Screen {
        game: game.to_string(),
        headline,
        detail,
        busy: phase != Phase::SignIn,
        // Whole percents, so the screen only changes when what it says does.
        progress: progress.map(|p| (p * 100.0).floor() / 100.0),
        buttons,
    }
}

fn explain(why: GaveUp, game: &str, args: &RunArgs) -> (String, String) {
    match why {
        GaveUp::NoBattleNet => (
            "Battle.net didn't start".into(),
            "Try again. If it keeps happening, open Battle.net on its own to see what's wrong."
                .into(),
        ),
        GaveUp::NotSignedIn => (
            "Battle.net is waiting for you to sign in".into(),
            "Try again and choose Show Battle.net to sign in.".into(),
        ),
        GaveUp::UpdateStuck => (
            format!("The update of {game} isn't moving"),
            "Open Battle.net to see what it's waiting for, then press Play again.".into(),
        ),
        GaveUp::NoGame => (
            format!("{game} didn't start"),
            format!(
                "Battle.net didn't open it within {}s. It may need an update: open Battle.net and \
                 look for an Update button. Otherwise the game may need longer (raise its startup \
                 wait under Advanced in bnet-steam-launcher), or its launch code ({}) is wrong.",
                args.startup_wait, args.code
            ),
        ),
    }
}

// --- Telling the user about a failure ---------------------------------------------------------

/// Windows: an error box that closes itself after 30 seconds, so one hidden behind Big Picture
/// can't leave Steam stuck on "In-game". Linux: a desktop notification (Desktop Mode only). Only
/// used when the status screen can't be shown.
fn show_error(msg: &str) {
    let text = format!("{msg}\n\nLog: {}", log_path().display());
    #[cfg(windows)]
    {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            crate::winmsg::error_box("Battle.net launcher", &text);
            let _ = tx.send(());
        });
        let _ = rx.recv_timeout(Duration::from_secs(30));
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("notify-send")
            .args([
                "--app-name=Battle.net launcher",
                "--urgency=critical",
                "Battle.net launch failed",
                &text,
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(processes: &[&str], dirs: &[&str]) -> RunArgs {
        RunArgs {
            code: "WoWF".into(),
            processes: processes.iter().map(|s| s.to_string()).collect(),
            game_dirs: dirs.iter().map(|s| s.to_string()).collect(),
            bnet_exe: None,
            bnet_max_wait: None,
            settle_delay: None,
            retry_after: 10,
            startup_wait: 120,
            relaunch_grace: 10,
            no_popup: true,
            no_status: true,
            command: Vec::new(),
        }
    }

    fn proc(name: &str, path: Option<&str>) -> Proc {
        Proc {
            pid: 1,
            name: name.into(),
            path: path.map(procs::normalize),
        }
    }

    #[test]
    fn stale_lock_is_reclaimed() {
        let lock =
            std::env::temp_dir().join(format!("bnet-launcher-test-{}.lock", std::process::id()));
        // A PID that can't be running, as left behind by a hard-killed run.
        std::fs::write(&lock, "4294967290").unwrap();
        assert_eq!(take_lock(&lock, "WoWF"), Ok(()));
        assert_eq!(
            std::fs::read_to_string(&lock).unwrap(),
            format!("{}\nWoWF", std::process::id())
        );
        // An empty lock (a crash right after creating it) is reclaimed too.
        std::fs::write(&lock, "").unwrap();
        assert_eq!(take_lock(&lock, "WoWF"), Ok(()));
        std::fs::remove_file(&lock).unwrap();
    }

    /// How long one process scan (as done for every game check) and one Steam check take:
    /// cargo test --release scan_cost -- --ignored --nocapture
    #[test]
    #[ignore]
    fn scan_cost() {
        let time = |f: &dyn Fn()| {
            let start = Instant::now();
            for _ in 0..20 {
                f();
            }
            start.elapsed() / 20
        };
        println!("snapshot:  {:?}", time(&|| drop(procs::snapshot())));
        println!(
            "any_named: {:?}",
            time(&|| {
                std::hint::black_box(procs::any_named(&["steam.exe", "steam"]));
            })
        );
    }

    #[test]
    fn wrong_process_name_still_found_by_folder() {
        // The bug that caused repeated launches: watching for WowB while the game runs as Wow.
        let m = GameMatcher::new(&args(&["WowB"], &["O:/Blizzard/World of Warcraft"]));
        assert!(m.is_game(&proc(
            "wow.exe",
            Some("O:\\Blizzard\\World of Warcraft\\_forever_\\Wow.exe")
        )));
        assert!(m.is_game(&proc("wowb.exe", None)));
    }

    #[test]
    fn folder_helpers_and_lookalikes_ignored() {
        let m = GameMatcher::new(&args(&["Wow"], &["O:/Blizzard/World of Warcraft/"]));
        assert!(!m.is_game(&proc(
            "world of warcraft launcher.exe",
            Some("o:/blizzard/world of warcraft/world of warcraft launcher.exe")
        )));
        assert!(!m.is_game(&proc(
            "blizzarderror.exe",
            Some("o:/blizzard/world of warcraft/_forever_/blizzarderror.exe")
        )));
        assert!(!m.is_game(&proc("wowclassic.exe", Some("c:/games/wowclassic.exe"))));
        // A sibling folder that merely starts with the same name.
        assert!(!m.is_game(&proc(
            "x.exe",
            Some("o:/blizzard/world of warcraft 2/x.exe")
        )));
    }

    #[test]
    fn versions_sharing_a_folder_are_told_apart() {
        let base = "O:/Blizzard/World of Warcraft";
        let wow = |version: &str| proc("wow.exe", Some(&format!("{base}/{version}/Wow.exe")));
        let mut m = GameMatcher::new(&args(&["Wow"], &[&format!("{base}/_forever_")]));
        assert!(m.is_game(&wow("_forever_")));
        assert!(!m.is_game(&wow("_retail_")));
        // A version installed after the shortcut was made is in Battle.net's records.
        m.add_dir(&format!("{base}/_forever_beta_"));
        assert!(m.is_game(&wow("_forever_beta_")));
        // A game that moved is still found by name.
        assert!(m.is_game(&proc("wow.exe", Some("d:/wow/wow.exe"))));
        // Shortcuts made before versions were told apart keep working.
        let old = GameMatcher::new(&args(&["Wow"], &[base]));
        assert!(old.is_game(&wow("_forever_")));
    }
}
