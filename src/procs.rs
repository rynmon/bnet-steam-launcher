//! Process lookups. Game and Battle.net processes are described by their Windows exe path, on
//! Windows natively and on Linux as seen through Wine.

use std::time::{Duration, Instant};

use crate::flow::Windows;

#[derive(Clone, Debug)]
pub struct Proc {
    pub pid: u32,
    /// Exe file name, lowercase, e.g. "wow.exe".
    pub name: String,
    /// Full Windows exe path, lowercase with forward slashes, when it can be read.
    pub path: Option<String>,
}

/// Windows: calls `f(pid, exe file name)` for every process, from one Toolhelp snapshot, until
/// it returns false. This reads only the kernel's process list, so it's cheap and also sees
/// protected processes.
#[cfg(windows)]
fn each_process(mut f: impl FnMut(u32, String) -> bool) {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut more = Process32FirstW(snap, &mut entry) != 0;
        while more {
            let name = &entry.szExeFile;
            let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
            if !f(entry.th32ProcessID, String::from_utf16_lossy(&name[..len])) {
                break;
            }
            more = Process32NextW(snap, &mut entry) != 0;
        }
        CloseHandle(snap);
    }
}

/// Windows: a process's full exe path, or None if it can't be opened (protected, elevated, or
/// gone).
#[cfg(windows)]
fn exe_path(pid: u32) -> Option<String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len);
        CloseHandle(h);
        (ok != 0).then(|| String::from_utf16_lossy(&buf[..len as usize]))
    }
}

/// Linux: the IDs of all processes.
#[cfg(not(windows))]
fn pids() -> impl Iterator<Item = u32> {
    std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
}

/// Whether any native process has one of these names (case-insensitive).
#[cfg(windows)]
pub fn any_named(names: &[&str]) -> bool {
    let mut found = false;
    each_process(|_, name| {
        found = names.iter().any(|n| name.eq_ignore_ascii_case(n));
        !found
    });
    found
}

/// Whether any native process has one of these names (case-insensitive).
#[cfg(not(windows))]
pub fn any_named(names: &[&str]) -> bool {
    pids().any(|pid| {
        std::fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|comm| {
            names
                .iter()
                .any(|n| comm.trim_end().eq_ignore_ascii_case(n))
        })
    })
}

/// Whether `pid` is alive and its exe path (Windows) or command line (Linux) mentions `needle`.
#[cfg(windows)]
pub fn pid_mentions(pid: u32, needle: &str) -> bool {
    let needle = needle.to_ascii_lowercase();
    is_alive(pid) && exe_path(pid).is_some_and(|p| p.to_ascii_lowercase().contains(&needle))
}

/// Whether `pid` is alive and its exe path (Windows) or command line (Linux) mentions `needle`.
#[cfg(not(windows))]
pub fn pid_mentions(pid: u32, needle: &str) -> bool {
    let needle = needle.to_ascii_lowercase();
    is_alive(pid)
        && std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|raw| {
            String::from_utf8_lossy(&raw)
                .to_ascii_lowercase()
                .contains(&needle)
        })
}

/// Whether a process with this ID exists, from the process list. Unlike `is_alive`, this works
/// for protected processes (some games with anti-cheat) that can't be opened.
#[cfg(windows)]
fn listed(pid: u32) -> bool {
    let mut found = false;
    each_process(|p, _| {
        found = p == pid;
        !found
    });
    found
}

/// Windows: every process (exe paths are readable for all but protected/elevated ones).
#[cfg(windows)]
pub fn snapshot() -> Vec<Proc> {
    let mut out = Vec::new();
    each_process(|pid, name| {
        // 0 is the idle process and 4 the kernel ("System"): neither has an exe to read.
        let path = (pid > 4).then(|| exe_path(pid)).flatten();
        out.push(Proc {
            pid,
            name: name.to_ascii_lowercase(),
            path: path.map(|p| normalize(&p)),
        });
        true
    });
    out
}

/// Linux: only real Windows-side processes running under Wine. Every Linux process in Steam's
/// launch chain (reaper, steam-launch-wrapper, proton, this launcher) has the Battle.net.exe path
/// in its arguments too, but only the Wine process itself reports a "C:\..." command line.
#[cfg(not(windows))]
pub fn snapshot() -> Vec<Proc> {
    let mut out = Vec::new();
    for pid in pids() {
        let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
            continue;
        };
        let line = String::from_utf8_lossy(&raw).replace('\0', " ");
        if let Some((name, path)) = parse_wine_cmdline(&line) {
            out.push(Proc {
                pid,
                name,
                path: Some(path),
            });
        }
    }
    out
}

/// Pulls the exe out of a Wine process's command line: `C:\dir\Game.exe -arg` ->
/// ("game.exe", "c:/dir/game.exe"). None if it isn't a Windows-side process.
#[cfg_attr(windows, allow(dead_code))]
fn parse_wine_cmdline(line: &str) -> Option<(String, String)> {
    let line = line
        .trim_start()
        .trim_start_matches('"')
        .to_ascii_lowercase();
    let bytes = line.as_bytes();
    if bytes.len() < 3 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' || bytes[2] != b'\\' {
        return None;
    }
    // The exe path can contain spaces, so it ends at the first ".exe" followed by a separator.
    let mut search = 0;
    while let Some(i) = line[search..].find(".exe") {
        let end = search + i + 4;
        if matches!(line.as_bytes().get(end), None | Some(b' ' | b'"')) {
            let path = normalize(&line[..end]);
            let name = path.rsplit('/').next().unwrap_or(&path).to_string();
            return Some((name, path));
        }
        search = end;
    }
    None
}

pub fn normalize(path: &str) -> String {
    path.to_ascii_lowercase().replace('\\', "/")
}

/// Turns "Wow" / "Wow.exe" into "wow.exe".
pub fn exe_name(name: &str) -> String {
    let n = name.trim().to_ascii_lowercase();
    if n.ends_with(".exe") {
        n
    } else {
        format!("{n}.exe")
    }
}

#[cfg(windows)]
pub fn is_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };
    unsafe {
        let h = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if h.is_null() {
            // Can't open it (a protected process, or it's gone): ask the process list instead.
            return listed(pid);
        }
        let alive = WaitForSingleObject(h, 0) == WAIT_TIMEOUT;
        CloseHandle(h);
        alive
    }
}

#[cfg(not(windows))]
pub fn is_alive(pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    // State is the field after the ")" that closes the command name; Z = exited but not reaped.
    !stat
        .rsplit_once(')')
        .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z'))
}

/// Blocks until the process exits.
#[cfg(windows)]
pub fn wait_exit(pid: u32) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        INFINITE, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };
    unsafe {
        let h = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if h.is_null() {
            // A protected process (some games with anti-cheat) can't be waited on directly:
            // returning here would look like an instant exit, so poll the process list instead.
            while listed(pid) {
                std::thread::sleep(std::time::Duration::from_secs(2));
            }
            return;
        }
        WaitForSingleObject(h, INFINITE);
        CloseHandle(h);
    }
}

#[cfg(not(windows))]
pub fn wait_exit(pid: u32) {
    while is_alive(pid) {
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

/// Asks the processes to stop (Linux: SIGTERM), or kills them outright (`force`).
/// Windows has no polite equivalent for another app's processes, so both kill.
#[cfg(windows)]
pub fn stop(pids: &[u32], _force: bool) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};
    for &pid in pids {
        unsafe {
            let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
            if !h.is_null() {
                TerminateProcess(h, 1);
                CloseHandle(h);
            }
        }
    }
}

#[cfg(not(windows))]
pub fn stop(pids: &[u32], force: bool) {
    let sig = if force { libc::SIGKILL } else { libc::SIGTERM };
    for &pid in pids {
        if let Ok(pid) = i32::try_from(pid) {
            unsafe {
                libc::kill(pid, sig);
            }
        }
    }
}

/// Looks up Battle.net's windows by title, to tell its login window from the main one.
#[derive(Default)]
pub struct BnetWindows {
    #[cfg(not(windows))]
    x11: Option<(x11rb::rust_connection::RustConnection, usize)>,
    #[cfg_attr(not(windows), allow(dead_code))]
    keep_down: KeepDown,
}

impl BnetWindows {
    #[cfg(windows)]
    pub fn look(&mut self, pids: &[u32]) -> Windows {
        sort_titles(visible_windows(pids).into_iter().map(|w| w.1).collect())
    }

    /// Windows: minimizes Battle.net's main window if it just came up by itself, so it doesn't
    /// cover the status screen. It's minimized rather than hidden so that it stays on the
    /// taskbar, within reach. The login window is left alone.
    #[cfg(windows)]
    pub fn keep_down(&mut self, pids: &[u32]) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            IsIconic, SW_SHOWMINNOACTIVE, ShowWindowAsync,
        };
        let up: Vec<isize> = visible_windows(pids)
            .into_iter()
            .filter(|(w, title)| is_main_title(title) && unsafe { IsIconic(*w as _) } == 0)
            .map(|(w, _)| w)
            .collect();
        for window in self.keep_down.check(Instant::now(), &up) {
            unsafe {
                ShowWindowAsync(window as _, SW_SHOWMINNOACTIVE);
            }
        }
    }

    /// Windows: brings Battle.net's windows back up, in front.
    #[cfg(windows)]
    pub fn bring_up(&mut self, pids: &[u32]) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            IsIconic, SW_RESTORE, SetForegroundWindow, ShowWindowAsync,
        };
        for (window, title) in visible_windows(pids) {
            if title.trim().is_empty() {
                continue;
            }
            unsafe {
                if IsIconic(window as _) != 0 {
                    ShowWindowAsync(window as _, SW_RESTORE);
                }
                SetForegroundWindow(window as _);
            }
        }
    }

    /// Only needed on Windows. In Game Mode one window shows at a time, and the status screen
    /// keeps itself in front.
    #[cfg(not(windows))]
    pub fn keep_down(&mut self, _pids: &[u32]) {}

    #[cfg(not(windows))]
    pub fn bring_up(&mut self, _pids: &[u32]) {}

    /// A launch command was just sent, which can bring Battle.net's window up.
    pub fn command_sent(&mut self) {
        self.keep_down.sent(Instant::now());
    }

    /// Linux: through the X server Proton shows windows on. Under gamescope that's the game's own.
    #[cfg(not(windows))]
    pub fn look(&mut self, _pids: &[u32]) -> Windows {
        if self.x11.is_none() {
            self.x11 = x11rb::connect(None).ok();
        }
        let Some((conn, screen)) = &self.x11 else {
            return Windows::default();
        };
        match wine_window_titles(conn, *screen) {
            Ok(titles) => sort_titles(titles),
            Err(_) => {
                self.x11 = None;
                Windows::default()
            }
        }
    }
}

fn is_main_title(title: &str) -> bool {
    let title = title.trim();
    title.eq_ignore_ascii_case("Battle.net") || title.eq_ignore_ascii_case("Blizzard Battle.net")
}

fn sort_titles(titles: Vec<String>) -> Windows {
    let mut w = Windows {
        known: true,
        ..Default::default()
    };
    for title in titles {
        if is_main_title(&title) {
            w.main = true;
            continue;
        }
        let title = title.to_lowercase();
        if title.contains("battle.net")
            && !["setup", "update", "install"]
                .iter()
                .any(|s| title.contains(s))
        {
            // "Battle.net Login", or its translation.
            w.login = true;
        }
    }
    w
}

/// The titles of the visible windows Wine programs have open.
#[cfg(not(windows))]
fn wine_window_titles(
    conn: &x11rb::rust_connection::RustConnection,
    screen: usize,
) -> Result<Vec<String>, x11rb::errors::ReplyError> {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, MapState};

    let net_name = conn.intern_atom(false, b"_NET_WM_NAME")?.reply()?.atom;
    let mut titles = Vec::new();
    // Window managers put a program's window inside one or two of their own.
    let mut level = vec![conn.setup().roots[screen].root];
    for _ in 0..3 {
        let mut next = Vec::new();
        for parent in level {
            // Any window can close while it's being looked at, so those are just skipped.
            if let Ok(tree) = conn.query_tree(parent)?.reply() {
                next.extend(tree.children);
            }
        }
        for &window in &next {
            let text = |property: u32| -> Result<String, x11rb::errors::ReplyError> {
                let value = conn
                    .get_property(false, window, property, AtomEnum::ANY, 0, 256)?
                    .reply();
                Ok(value.map_or_else(
                    |_| String::new(),
                    |v| String::from_utf8_lossy(&v.value).into_owned(),
                ))
            };
            // Proton names the class after the Steam app, plain Wine after the exe.
            let class = text(AtomEnum::WM_CLASS.into())?.to_ascii_lowercase();
            if !class.contains("steam_app_")
                && !class.contains("steam_proton")
                && !class.contains(".exe")
            {
                continue;
            }
            let visible = conn
                .get_window_attributes(window)?
                .reply()
                .is_ok_and(|a| a.map_state == MapState::VIEWABLE);
            if visible {
                let title = text(net_name)?;
                titles.push(if title.is_empty() {
                    text(AtomEnum::WM_NAME.into())?
                } else {
                    title
                });
            }
        }
        level = next;
    }
    Ok(titles)
}

/// These processes' visible top-level windows (minimized ones included): handle and title.
#[cfg(windows)]
fn visible_windows(pids: &[u32]) -> Vec<(isize, String)> {
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GW_OWNER, GetWindow, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible,
    };
    struct Search<'a> {
        pids: &'a [u32],
        found: Vec<(isize, String)>,
    }
    unsafe extern "system" fn visit(hwnd: HWND, lparam: LPARAM) -> i32 {
        unsafe {
            let search = &mut *(lparam as *mut Search);
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if search.pids.contains(&pid)
                && IsWindowVisible(hwnd) != 0
                && GetWindow(hwnd, GW_OWNER).is_null()
            {
                let mut buf = [0u16; 256];
                let len = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
                let len = usize::try_from(len).unwrap_or(0);
                let title = String::from_utf16_lossy(&buf[..len]);
                search.found.push((hwnd as isize, title));
            }
            1
        }
    }
    let mut search = Search {
        pids,
        found: Vec::new(),
    };
    unsafe {
        EnumWindows(Some(visit), &mut search as *mut Search as LPARAM);
    }
    search.found
}

/// Decides when Battle.net's main window should be minimized: when it opens, and when a launch
/// command brings it up. If it comes up at any other time the player opened it, and from then on
/// it's left alone.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Default)]
struct KeepDown {
    /// Each window, and until when it's kept down.
    seen: Vec<(isize, Instant)>,
    sent_until: Option<Instant>,
    opened_by_player: bool,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl KeepDown {
    const AFTER_OPENING: Duration = Duration::from_secs(5);
    const AFTER_COMMAND: Duration = Duration::from_secs(4);

    fn sent(&mut self, now: Instant) {
        self.sent_until = Some(now + Self::AFTER_COMMAND);
    }

    /// Of the main windows that are up (not minimized) now, the ones to minimize.
    fn check(&mut self, now: Instant, up: &[isize]) -> Vec<isize> {
        let mut down = Vec::new();
        for &window in up {
            let until = match self.seen.iter().find(|(w, _)| *w == window) {
                Some(&(_, until)) => until,
                None => {
                    let until = now + Self::AFTER_OPENING;
                    self.seen.push((window, until));
                    until
                }
            };
            if now < until || self.sent_until.is_some_and(|t| now < t) {
                down.push(window);
            } else {
                self.opened_by_player = true;
            }
        }
        if self.opened_by_player {
            down.clear();
        }
        down
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wine_cmdlines() {
        assert_eq!(
            parse_wine_cmdline(
                "C:\\Program Files (x86)\\Battle.net\\Battle.net.exe --exec=launch WoWF"
            ),
            Some((
                "battle.net.exe".into(),
                "c:/program files (x86)/battle.net/battle.net.exe".into()
            ))
        );
        assert_eq!(
            parse_wine_cmdline("O:\\Blizzard\\World of Warcraft\\_forever_\\Wow.exe"),
            Some((
                "wow.exe".into(),
                "o:/blizzard/world of warcraft/_forever_/wow.exe".into()
            ))
        );
        // A Linux wrapper that merely mentions the exe as an argument doesn't count.
        assert_eq!(
            parse_wine_cmdline("/usr/bin/proton run C:\\x\\Battle.net.exe"),
            None
        );
        // ".exe" inside a folder name isn't the end of the path.
        assert_eq!(
            parse_wine_cmdline("C:\\a.exed\\b.exe"),
            Some(("b.exe".into(), "c:/a.exed/b.exe".into()))
        );
    }

    #[test]
    fn window_titles_tell_login_from_main() {
        let look = |titles: &[&str]| {
            let w = sort_titles(titles.iter().map(|t| t.to_string()).collect());
            (w.main, w.login)
        };
        assert_eq!(look(&["", "Battle.net"]), (true, false));
        assert_eq!(look(&["Battle.net Login"]), (false, true));
        assert_eq!(
            look(&["Battle.net Update", "World of Warcraft"]),
            (false, false)
        );
    }

    #[test]
    fn battlenet_is_only_minimized_when_it_came_up_by_itself() {
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        let mut k = KeepDown::default();
        assert_eq!(k.check(at(0), &[1]), [1], "just opened");
        assert!(k.check(at(1), &[]).is_empty());
        k.sent(at(10));
        assert_eq!(k.check(at(12), &[1]), [1], "raised by a command");
        assert_eq!(
            k.check(at(20), &[2]),
            [2],
            "another window, e.g. after signing in"
        );
        assert!(k.check(at(40), &[1]).is_empty(), "opened by the player");
        k.sent(at(41));
        assert!(k.check(at(42), &[1]).is_empty(), "and left alone since");
    }

    /// With a real maximized window, standing in for Battle.net's.
    #[cfg(windows)]
    #[test]
    fn minimizes_and_restores_a_real_window() {
        use windows_sys::Win32::UI::WindowsAndMessaging::*;
        let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
        let (class, title) = (wide("STATIC"), wide("Battle.net"));
        let window = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                title.as_ptr(),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE | WS_MAXIMIZE,
                0,
                0,
                600,
                400,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        assert!(!window.is_null());
        let settle = || {
            let end = Instant::now() + Duration::from_millis(500);
            while Instant::now() < end {
                unsafe {
                    let mut msg = std::mem::zeroed();
                    while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                        DispatchMessageW(&msg);
                    }
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        let minimized = || unsafe { IsIconic(window) != 0 };
        let pids = [std::process::id()];
        let mut windows = BnetWindows::default();
        settle();
        assert!(!minimized());
        windows.keep_down(&pids);
        settle();
        assert!(minimized());
        assert!(windows.look(&pids).main, "still seen while minimized");
        windows.bring_up(&pids);
        settle();
        assert!(!minimized());
        unsafe {
            assert!(IsZoomed(window) != 0, "maximized again, as it was");
            DestroyWindow(window);
        }
    }

    #[test]
    fn exe_names() {
        assert_eq!(exe_name("Wow"), "wow.exe");
        assert_eq!(exe_name("Wow.EXE"), "wow.exe");
    }
}
