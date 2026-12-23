//! Adding games to Steam and removing them: shared by the window and the command line.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::bnet::{self, BnetEnv};
use crate::config::{Config, GameSettings};
use crate::steam::{self, NewShortcut, ShortcutInfo, Shortcuts, SteamInstall};

/// A game that can be added: from the catalog, or an installed game the catalog doesn't know.
#[derive(Clone, Debug)]
pub struct GameRow {
    pub name: String,
    pub code: String,
    pub processes: Vec<String>,
    /// Install folders (Windows form, as Battle.net stores them).
    pub game_dirs: Vec<String>,
    pub icon: Option<PathBuf>,
    pub installed: bool,
    /// "verified", "multiple", "single", or "guessed" (installed but not in the catalog).
    pub status: String,
    /// Names earlier versions of the app used for this game's shortcut.
    pub old_names: Vec<String>,
    /// Launch timings chosen in the window's advanced settings.
    pub settings: GameSettings,
}

impl GameRow {
    pub fn key(&self) -> String {
        self.code.to_ascii_lowercase()
    }
}

/// Every catalog game plus any installed game the catalog doesn't know; installed ones first.
pub fn game_rows(env: Option<&BnetEnv>, config: &Config) -> Vec<GameRow> {
    let installs = env.and_then(|e| e.installs().ok()).unwrap_or_default();
    let catalog = bnet::catalog();
    let mut rows: Vec<GameRow> = catalog
        .iter()
        .map(|game| {
            let mine: Vec<&bnet::Install> = installs.iter().filter(|i| i.matches(game)).collect();
            let mut game_dirs: Vec<String> = Vec::new();
            for dir in mine.iter().map(|i| i.game_dir()) {
                if !game_dirs.contains(&dir) {
                    game_dirs.push(dir);
                }
            }
            GameRow {
                name: game.name.clone(),
                code: game.code.clone(),
                processes: game.processes.clone(),
                game_dirs,
                // Steam on Linux can't take an icon from an .exe, so there's no point looking.
                icon: env
                    .filter(|_| cfg!(windows))
                    .and_then(|e| mine.iter().find_map(|i| e.find_game_exe(i, Some(game)))),
                installed: !mine.is_empty(),
                status: game.status.clone(),
                old_names: game.old_names.clone(),
                settings: config.game(&game.code),
            }
        })
        .collect();
    for install in &installs {
        if catalog.iter().any(|g| install.matches(g)) {
            continue;
        }
        // Battle.net's product codes usually are the launch codes; mark it as a guess.
        rows.push(GameRow {
            name: format!("{} (not in the game list)", install.uid),
            code: install.product_code.clone(),
            processes: Vec::new(),
            game_dirs: vec![install.game_dir()],
            icon: None,
            installed: true,
            status: "guessed".into(),
            old_names: Vec::new(),
            settings: config.game(&install.product_code),
        });
    }
    rows.sort_by_key(|r| !r.installed);
    rows
}

/// Which Battle.net to use when several Proton prefixes have one: the one chosen in the window,
/// else the one the existing shortcuts use, else the first.
pub fn pick_env(envs: &[BnetEnv], config: &Config, shortcuts: &[ShortcutInfo]) -> usize {
    let chosen = envs
        .iter()
        .position(|e| e.bnet_exe.as_os_str() == config.bnet_exe.as_str());
    let in_use = || {
        envs.iter().position(|e| {
            let exe = quoted_path(&e.bnet_exe);
            shortcuts.iter().any(|s| s.is_ours() && s.exe == exe)
        })
    };
    chosen.or_else(in_use).unwrap_or(0)
}

// --- Where the launcher lives -----------------------------------------------------------------

pub fn exe_file_name() -> String {
    format!("{}{}", crate::EXE_STEM, std::env::consts::EXE_SUFFIX)
}

/// The fixed place shortcuts point at, so they keep working if the download is moved or deleted.
pub fn installed_exe_path() -> Result<PathBuf> {
    let base = if cfg!(windows) {
        dirs::data_local_dir()
    } else {
        dirs::data_dir()
    };
    Ok(base
        .context("no user data folder")?
        .join(crate::EXE_STEM)
        .join(exe_file_name()))
}

/// The file to open to start this app again. Inside an AppImage that's the AppImage itself:
/// `current_exe()` is then in a temporary mount that disappears when the app exits.
pub fn own_file() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    // Both are set by the AppImage's runtime, and inherited by programs started from one, so they
    // only count if this executable is inside that mount.
    let mount = std::env::var_os("APPDIR").filter(|d| !d.is_empty());
    match (mount, std::env::var_os("APPIMAGE")) {
        (Some(mount), Some(file)) if exe.starts_with(&mount) => Some(file.into()),
        _ => Some(exe),
    }
}

/// Copies this executable to `installed_exe_path()` (unless that's what's running) and returns it.
/// It also points the app's Start menu / application menu entry at that copy.
pub fn install_self() -> Result<PathBuf> {
    let target = copy_self()?;
    // Only a convenience, so a failure here mustn't stop the save.
    let _ = install_menu_entry(&target);
    Ok(target)
}

/// The name the app is listed under in the Start menu / application menu (the project's name, so
/// searching "bnet" or "steam launcher" finds it).
const MENU_NAME: &str = "bnet-steam-launcher";

/// Windows: a Start menu shortcut, so searching the Start menu finds the app. It goes in the
/// user's own Start menu folder, so no admin rights are needed.
#[cfg(windows)]
pub fn install_menu_entry(exe: &Path) -> Result<()> {
    let programs = dirs::data_dir()
        .context("no user data folder")?
        .join(r"Microsoft\Windows\Start Menu\Programs");
    std::fs::create_dir_all(&programs)?;
    let mut link = mslnk::ShellLink::new(exe)?;
    link.set_name(Some(
        "Add Battle.net games to Steam with in-game status, overlay and Steam Input".into(),
    ));
    if let Some(dir) = exe.parent() {
        link.set_working_dir(Some(dir.display().to_string()));
    }
    link.set_icon_location(Some(exe.display().to_string()));
    link.create_lnk(programs.join(format!("{MENU_NAME}.lnk")))?;
    Ok(())
}

#[cfg(windows)]
fn menu_entry_files() -> Vec<PathBuf> {
    let Some(programs) = dirs::data_dir().map(|d| d.join(r"Microsoft\Windows\Start Menu\Programs"))
    else {
        return Vec::new();
    };
    vec![programs.join(format!("{MENU_NAME}.lnk"))]
}

#[cfg(not(windows))]
fn menu_entry_files() -> Vec<PathBuf> {
    let Some(data) = dirs::data_dir() else {
        return Vec::new();
    };
    vec![
        data.join(format!("applications/{}.desktop", crate::EXE_STEM)),
        data.join(format!(
            "icons/hicolor/256x256/apps/{}.png",
            crate::EXE_STEM
        )),
    ]
}

/// Linux: installs the app icon and a `.desktop` entry in the user's own folders. Linux programs
/// can't carry an icon inside the executable like a Windows .exe; desktops find it through a
/// `.desktop` file whose name matches the window's app ID (set in gui.rs). This also puts the app
/// in the application menu.
#[cfg(not(windows))]
pub fn install_menu_entry(exe: &Path) -> Result<()> {
    let data = dirs::data_dir().context("no user data folder")?;
    let icon_dir = data.join("icons/hicolor/256x256/apps");
    std::fs::create_dir_all(&icon_dir)?;
    let icon = icon_dir.join(format!("{}.png", crate::EXE_STEM));
    let png: &[u8] = include_bytes!("../assets/icon.png");
    if std::fs::read(&icon).ok().as_deref() != Some(png) {
        steam::write_atomic(&icon, png)?;
    }

    let apps = data.join("applications");
    std::fs::create_dir_all(&apps)?;
    // Exec quoting per the Desktop Entry spec: double quotes, with \ " ` $ escaped.
    let exec: String = exe
        .display()
        .to_string()
        .chars()
        .flat_map(|c| match c {
            '\\' | '"' | '`' | '$' => vec!['\\', c],
            c => vec![c],
        })
        .collect();
    let entry = format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name={MENU_NAME}\n\
         Comment=Add Battle.net games to Steam with in-game status, overlay and Steam Input\n\
         Exec=\"{exec}\"\n\
         Icon={stem}\n\
         Terminal=false\n\
         Categories=Game;Utility;\n\
         StartupWMClass={stem}\n",
        stem = crate::EXE_STEM
    );
    let path = apps.join(format!("{}.desktop", crate::EXE_STEM));
    if std::fs::read_to_string(&path).ok().as_deref() != Some(entry.as_str()) {
        steam::write_atomic(&path, entry.as_bytes())?;
    }
    Ok(())
}

fn copy_self() -> Result<PathBuf> {
    let target = installed_exe_path()?;
    let current = std::env::current_exe()?;
    if same_file(&current, &target) {
        return Ok(target);
    }
    let dir = target.parent().expect("has a parent");
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    if target.exists() && std::fs::read(&target).ok() == std::fs::read(&current).ok() {
        return Ok(target);
    }
    let tmp = target.with_extension("new");
    std::fs::copy(&current, &tmp).with_context(|| format!("copying to {}", tmp.display()))?;
    replace_installed(&tmp, &target)?;
    Ok(target)
}

/// Moves `new` to `target`, replacing what's there. Windows can't overwrite a running exe (a game
/// may be running through it right now, or it's this app), but it can rename one, so the current
/// file is moved aside to `.old` first.
pub fn replace_installed(new: &Path, target: &Path) -> Result<()> {
    if target.exists() {
        let old = target.with_extension("old");
        let _ = std::fs::remove_file(&old);
        std::fs::rename(target, &old).with_context(|| format!("replacing {}", target.display()))?;
    }
    std::fs::rename(new, target).with_context(|| format!("moving to {}", target.display()))
}

fn same_file(a: &Path, b: &Path) -> bool {
    matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

// --- Building a shortcut ----------------------------------------------------------------------

/// Quotes one argument for Steam's launch options: Windows command-line rules there, and a POSIX
/// shell on Linux (Steam runs Linux launch options through `sh`).
pub fn quote(arg: &str) -> String {
    let plain = !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:=+,@".contains(c));
    if plain {
        arg.to_string()
    } else if cfg!(windows) {
        format!("\"{}\"", arg.replace('"', "\\\""))
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}

/// The `run ...` arguments for a game.
pub fn run_args(row: &GameRow) -> String {
    let mut parts = vec!["run".to_string(), "--code".into(), quote(&row.code)];
    for p in &row.processes {
        parts.push("--process".into());
        parts.push(quote(p));
    }
    for d in &row.game_dirs {
        parts.push("--game-dir".into());
        parts.push(quote(d));
    }
    for (option, value) in row.settings.args() {
        parts.push(format!("{option} {value}"));
    }
    parts.join(" ")
}

fn quoted_path(p: &Path) -> String {
    format!("\"{}\"", p.display())
}

pub fn build_shortcut(
    row: &GameRow,
    launcher: &Path,
    env: Option<&BnetEnv>,
) -> Result<NewShortcut> {
    if cfg!(windows) {
        let dir = launcher.parent().context("launcher has no folder")?;
        Ok(NewShortcut {
            name: row.name.clone(),
            code: row.code.clone(),
            exe: quoted_path(launcher),
            start_dir: format!("\"{}\\\"", dir.display()),
            icon: row
                .icon
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            launch_options: run_args(row),
            old_names: row.old_names.clone(),
        })
    } else {
        // Linux: the target is Battle.net.exe under Proton; this launcher wraps Steam's command.
        let env = env.context("Battle.net wasn't found in any Proton prefix")?;
        let compat = env
            .compatdata
            .as_ref()
            .context("Battle.net prefix has no compatdata folder")?;
        let dir = env
            .bnet_exe
            .parent()
            .context("Battle.net.exe has no folder")?;
        Ok(NewShortcut {
            name: row.name.clone(),
            code: row.code.clone(),
            exe: quoted_path(&env.bnet_exe),
            start_dir: quoted_path(dir),
            icon: String::new(),
            // Every game shortcut shares the prefix Battle.net is installed in, instead of each
            // getting its own empty one.
            launch_options: format!(
                "STEAM_COMPAT_DATA_PATH={} {} {} -- %command%",
                quote(&compat.display().to_string()),
                quote(&launcher.display().to_string()),
                run_args(row)
            ),
            old_names: row.old_names.clone(),
        })
    }
}

/// Linux: the app ID whose compatdata folder holds the Battle.net prefix. Removing that shortcut
/// can make Steam delete the prefix, with Battle.net and every game installed in it.
pub fn prefix_owner(env: Option<&BnetEnv>) -> Option<u32> {
    env?.compatdata
        .as_ref()?
        .file_name()?
        .to_string_lossy()
        .parse()
        .ok()
}

/// Linux: which Proton version each shortcut uses, against the one Battle.net's prefix uses.
/// Everything in one prefix has to run with the same version, or each launch converts it back
/// and forth.
#[derive(Default)]
pub struct Proton {
    /// None if Steam's settings can't be read.
    tools: Option<std::collections::HashMap<u32, String>>,
    owner: Option<u32>,
}

impl Proton {
    pub fn load(steam: &SteamInstall, env: Option<&BnetEnv>) -> Self {
        if cfg!(windows) {
            return Proton::default();
        }
        Proton {
            tools: steam::compat_tools(&steam.config_vdf()),
            owner: prefix_owner(env),
        }
    }

    /// The version set for the shortcut Battle.net was installed through.
    fn wanted(&self) -> Option<&String> {
        self.tools.as_ref()?.get(&self.owner?)
    }

    /// Whether this shortcut's version is missing, or isn't the one Battle.net's prefix uses.
    pub fn needs_setting(&self, appid: u32) -> bool {
        let Some(tools) = &self.tools else {
            return false;
        };
        if self.owner == Some(appid) {
            return false;
        }
        match (self.wanted(), tools.get(&appid)) {
            (Some(wanted), have) => have != Some(wanted),
            // Without one of its own, a shortcut uses Steam's default for other titles, if set.
            (None, have) => have.is_none() && !tools.contains_key(&0),
        }
    }
}

// --- Applying changes -------------------------------------------------------------------------

/// Our shortcuts for a game row.
pub fn shortcuts_for<'a>(row: &GameRow, all: &'a [ShortcutInfo]) -> Vec<&'a ShortcutInfo> {
    all.iter()
        .filter(|s| {
            s.is_ours()
                && s.launch_code()
                    .is_some_and(|c| c.eq_ignore_ascii_case(&row.code))
        })
        .collect()
}

#[derive(Default)]
pub struct Changes<'a> {
    pub add: Vec<&'a GameRow>,
    /// Games already in Steam whose shortcut should be rewritten (see `outdated`).
    pub update: Vec<&'a GameRow>,
    pub remove: Vec<&'a GameRow>,
}

/// Whether the installed copy the shortcuts run is a different build from this one (an update
/// was downloaded). Saving replaces it.
pub fn installed_copy_outdated() -> bool {
    let (Ok(installed), Ok(current)) = (installed_exe_path(), std::env::current_exe()) else {
        return false;
    };
    installed.is_file()
        && !same_file(&installed, &current)
        && std::fs::read(&installed).ok() != std::fs::read(&current).ok()
}

/// Why a game's existing shortcut (made by this app) should be rewritten, if it should: it was
/// made by an older version, its settings changed, it still has an old default name, or it uses a
/// different Proton version from Battle.net.
pub fn outdated(
    row: &GameRow,
    existing: &ShortcutInfo,
    env: Option<&BnetEnv>,
    proton: &Proton,
) -> Option<&'static str> {
    if row.old_names.contains(&existing.name) {
        return Some("rename");
    }
    let launcher = installed_exe_path().ok()?;
    let expected = build_shortcut(row, &launcher, env).ok()?;
    if expected.launch_options != existing.launch_options || expected.exe != existing.exe {
        return Some("settings");
    }
    proton.needs_setting(existing.appid).then_some("proton")
}

/// Writes the changes to `shortcuts_path`. For a real Steam account (`real_account`), Steam must
/// not be running (it would overwrite the changes when it exits), and on Linux the Proton setting
/// of each shortcut is updated too. `launcher` overrides where shortcuts point (tests only);
/// normally this executable is installed to its fixed place. Returns a line per change. If only
/// the Proton versions couldn't be set, that's one of the lines: the shortcuts are there, and stay
/// listed as needing an update until each has a version, set here or in Steam.
pub fn apply(
    steam: &SteamInstall,
    shortcuts_path: &Path,
    env: Option<&BnetEnv>,
    changes: &Changes,
    launcher: Option<&Path>,
    real_account: bool,
) -> Result<Vec<String>> {
    if real_account && SteamInstall::is_running() {
        bail!("Steam is running. Close it first, or it will overwrite the changes when it exits.");
    }
    let path = shortcuts_path;
    let mut shortcuts = Shortcuts::load(path)?;
    let mut report = Vec::new();
    let mut compat_changes: Vec<(u32, Option<String>)> = Vec::new();
    let owner = prefix_owner(env);

    // Linux: once Battle.net's installer (run through the shortcut this app made) has installed
    // Battle.net into that shortcut's prefix, point the shortcut at Battle.net itself.
    if let (Some(env), Some(owner)) = (env, owner)
        && shortcuts
            .entries()
            .iter()
            .any(|s| s.appid == owner && s.is_installer())
    {
        let dir = env
            .bnet_exe
            .parent()
            .context("Battle.net.exe has no folder")?;
        shortcuts.retarget(owner, &quoted_path(&env.bnet_exe), &quoted_path(dir));
        report.push(
            "The Battle.net shortcut now opens Battle.net instead of its installer".to_string(),
        );
    }

    if !changes.add.is_empty() || !changes.update.is_empty() {
        let launcher = match launcher {
            Some(l) => l.to_path_buf(),
            None => install_self()?,
        };
        // Linux: shortcuts use the same Proton version as the one Battle.net was installed with.
        let proton = Proton::load(steam, env);
        let tool = proton
            .wanted()
            .cloned()
            .unwrap_or_else(|| steam.best_proton());
        let mut set_proton = |appid| {
            let unknown = !cfg!(windows) && proton.tools.is_none();
            if unknown || proton.needs_setting(appid) {
                compat_changes.push((appid, Some(tool.clone())));
            }
        };
        for row in &changes.update {
            set_proton(shortcuts.upsert(&build_shortcut(row, &launcher, env)?));
            report.push(format!("Updated {}", row.name));
        }
        for row in &changes.add {
            let shortcut = build_shortcut(row, &launcher, env)?;
            let appid = shortcuts.upsert(&shortcut);
            set_proton(appid);
            report.push(format!("Added {}", row.name));
        }
    }

    for row in &changes.remove {
        let entries = shortcuts.entries();
        for s in shortcuts_for(row, &entries) {
            if Some(s.appid) == owner {
                report.push(format!(
                    "Kept {}: its shortcut holds the Proton prefix Battle.net is installed in, so removing it could delete Battle.net and your games",
                    s.name
                ));
                continue;
            }
            if shortcuts.remove_ours(s.appid) {
                if !cfg!(windows) {
                    compat_changes.push((s.appid, None));
                }
                report.push(format!("Removed {}", s.name));
            }
        }
    }

    shortcuts.save(path)?;
    if real_account && !cfg!(windows) {
        report.extend(proton_warning(steam, &compat_changes));
    }
    Ok(report)
}

/// Sets Proton versions; what went wrong, if something did, as a line for the user.
fn proton_warning(steam: &SteamInstall, changes: &[(u32, Option<String>)]) -> Option<String> {
    steam::set_compat_tools(&steam.config_vdf(), changes)
        .err()
        .map(|e| format!("The Proton versions weren't set: {e:#}"))
}

/// The app IDs games will have once added, without changing anything: artwork can be downloaded
/// under them while Steam is still open.
pub fn planned_ids(
    shortcuts_path: &Path,
    env: Option<&BnetEnv>,
    rows: &[&GameRow],
) -> Result<Vec<(u32, String)>> {
    let launcher = installed_exe_path()?;
    let mut shortcuts = Shortcuts::load(shortcuts_path)?;
    rows.iter()
        .map(|row| {
            let appid = shortcuts.upsert(&build_shortcut(row, &launcher, env)?);
            Ok((appid, row.name.clone()))
        })
        .collect()
}

/// Downloads artwork for shortcuts of the account whose shortcuts file this is. A line for each.
pub fn fetch_artwork(shortcuts_path: &Path, games: &[(u32, String)], key: &str) -> Vec<String> {
    let grid = shortcuts_path.with_file_name("grid");
    games
        .iter()
        .map(|(appid, name)| {
            crate::artwork::fetch(name, *appid, &grid, key)
                .unwrap_or_else(|e| format!("{name}: artwork failed: {e:#}"))
        })
        .collect()
}

// --- Installing Battle.net ----------------------------------------------------------------------

/// Battle.net's official installer (redirects to the current Battle.net-Setup.exe).
const INSTALLER_URL: &str = "https://www.battle.net/download/getInstallerForGame?os=win&gameProgram=BATTLENET_APP&version=Live";
pub const INSTALLER_NAME: &str = "Battle.net-Setup.exe";

fn download_installer() -> Result<PathBuf> {
    let dir = installed_exe_path()?
        .parent()
        .expect("has a parent")
        .to_path_buf();
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(INSTALLER_NAME);
    crate::net::download(INSTALLER_URL, &path, &[])?;
    Ok(path)
}

/// Windows: downloads Battle.net's installer and starts it.
pub fn install_bnet_windows() -> Result<String> {
    let installer = download_installer()?;
    std::process::Command::new(&installer)
        .spawn()
        .with_context(|| format!("starting {}", installer.display()))?;
    Ok("Battle.net's installer is open. Install Battle.net, sign in and install your games, then press Refresh.".into())
}

/// Linux: downloads Battle.net's installer and adds it to Steam as a "Battle.net" shortcut running
/// under Proton, so Battle.net gets installed into that shortcut's prefix. Steam must be closed.
/// Returns the shortcut's app ID, to start it with once Steam is back.
pub fn add_bnet_installer(steam: &SteamInstall, shortcuts_path: &Path) -> Result<u32> {
    if SteamInstall::is_running() {
        bail!("Steam is running. Close it first, or it will overwrite the changes when it exits.");
    }
    let installer = download_installer()?;
    let mut shortcuts = Shortcuts::load(shortcuts_path)?;
    let appid = shortcuts.upsert(&NewShortcut {
        name: "Battle.net".into(),
        code: String::new(),
        exe: quoted_path(&installer),
        start_dir: quoted_path(installer.parent().expect("has a parent")),
        icon: String::new(),
        launch_options: String::new(),
        old_names: Vec::new(),
    });
    shortcuts.save(shortcuts_path)?;
    steam::set_compat_tools(&steam.config_vdf(), &[(appid, Some(steam.best_proton()))])?;
    Ok(appid)
}

// --- Uninstalling ------------------------------------------------------------------------------

/// Removes everything the app added: its Steam shortcuts (except, on Linux, the one holding the
/// Battle.net prefix), their Proton settings, the menu entry, its settings and the installed
/// copy. Steam must be closed. Battle.net, the games and their prefix are left alone.
pub fn uninstall(
    steam: &SteamInstall,
    shortcuts_path: &Path,
    env: Option<&BnetEnv>,
) -> Result<Vec<String>> {
    if SteamInstall::is_running() {
        bail!("Steam is running. Close it first, or it will overwrite the changes when it exits.");
    }
    let mut report = Vec::new();
    let mut shortcuts = Shortcuts::load(shortcuts_path)?;
    let owner = prefix_owner(env);
    let mut compat_changes = Vec::new();
    let mut keep_installer = false;
    for s in shortcuts
        .entries()
        .into_iter()
        .filter(ShortcutInfo::is_ours)
    {
        // The shortcut Battle.net was installed through still counts when Battle.net wasn't found:
        // the install may be half done, or in another folder than usual.
        if Some(s.appid) == owner || (s.is_installer() && steam.has_prefix(s.appid)) {
            keep_installer |= s.is_installer();
            report.push(format!(
                "Kept \"{}\": it holds the Proton prefix Battle.net and your games are installed in",
                s.name
            ));
        } else if shortcuts.remove_ours(s.appid) {
            compat_changes.push((s.appid, None));
            report.push(format!("Removed {}", s.name));
        }
    }
    shortcuts.save(shortcuts_path)?;
    if !cfg!(windows) {
        report.extend(proton_warning(steam, &compat_changes));
    }

    for f in menu_entry_files() {
        let _ = std::fs::remove_file(f);
    }
    if let Some(dir) = crate::config::dir() {
        let _ = std::fs::remove_dir_all(dir);
    }
    report.push("Removed the menu entry and the app's settings".into());

    let dir = installed_exe_path()?
        .parent()
        .expect("has a parent")
        .to_path_buf();
    if dir.exists() {
        let running_from_it = std::env::current_exe()
            .ok()
            .and_then(|e| e.canonicalize().ok())
            .zip(dir.canonicalize().ok())
            .is_some_and(|(exe, dir)| exe.starts_with(dir));
        if keep_installer {
            // The shortcut that was kept runs it.
            for entry in std::fs::read_dir(&dir)?.flatten() {
                if entry.file_name() != INSTALLER_NAME {
                    std::fs::remove_file(entry.path())
                        .with_context(|| format!("deleting {}", entry.path().display()))?;
                }
            }
            report.push(format!(
                "Deleted the app from {}, keeping Battle.net's installer for that shortcut",
                dir.display()
            ));
        } else if running_from_it && cfg!(windows) {
            remove_after_exit(&dir)?;
            report.push(format!(
                "{} will be deleted when you close this window",
                dir.display()
            ));
        } else {
            std::fs::remove_dir_all(&dir).with_context(|| format!("deleting {}", dir.display()))?;
            report.push(format!("Deleted {}", dir.display()));
        }
    }
    report.push("Uninstalled. Battle.net and your games are untouched.".into());
    Ok(report)
}

/// Windows can't delete a running program, so a hidden PowerShell waits for this process to
/// exit and then deletes the folder.
#[cfg(windows)]
fn remove_after_exit(dir: &Path) -> Result<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let script = format!(
        "Wait-Process -Id {}; Start-Sleep -Seconds 1; Remove-Item -LiteralPath '{}' -Recurse -Force",
        std::process::id(),
        dir.display().to_string().replace('\'', "''")
    );
    std::process::Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            &script,
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .context("scheduling the folder's deletion")?;
    Ok(())
}

#[cfg(not(windows))]
fn remove_after_exit(dir: &Path) -> Result<()> {
    std::fs::remove_dir_all(dir).with_context(|| format!("deleting {}", dir.display()))
}

/// Whether Battle.net is running (it rewrites its settings file when it exits).
pub fn bnet_running() -> bool {
    crate::procs::snapshot()
        .iter()
        .any(|p| p.name == "battle.net.exe")
}

/// Linux Game Mode: Steam *is* the session there, so it can't be closed and restarted.
pub fn in_game_mode() -> bool {
    !cfg!(windows)
        && std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|d| d.eq_ignore_ascii_case("gamescope"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wowf() -> GameRow {
        GameRow {
            name: "World of Warcraft: Forever".into(),
            code: "WoWF".into(),
            processes: vec!["Wow".into(), "WowB".into()],
            game_dirs: vec!["O:/Blizzard/World of Warcraft".into()],
            icon: None,
            installed: true,
            status: "verified".into(),
            old_names: vec!["WoW Forever".into()],
            settings: GameSettings::default(),
        }
    }

    #[test]
    fn launch_options() {
        let mut row = wowf();
        let q = if cfg!(windows) { "\"" } else { "'" };
        let base = format!(
            "run --code WoWF --process Wow --process WowB --game-dir {q}O:/Blizzard/World of Warcraft{q}"
        );
        assert_eq!(run_args(&row), base);
        row.settings.startup_wait = Some(300);
        row.settings.relaunch_grace = Some(0);
        assert_eq!(
            run_args(&row),
            format!("{base} --startup-wait 300 --relaunch-grace 0")
        );
    }

    #[test]
    fn outdated_shortcuts() {
        let row = wowf();
        let launcher = installed_exe_path().unwrap();
        // Linux shortcuts target Battle.net inside a Proton prefix, so give it a stand-in one.
        let prefix = BnetEnv {
            bnet_exe: PathBuf::from("/p/pfx/drive_c/Program Files (x86)/Battle.net/Battle.net.exe"),
            product_db: PathBuf::new(),
            compatdata: Some(PathBuf::from("/p")),
        };
        let env = (!cfg!(windows)).then_some(&prefix);
        let current = build_shortcut(&row, &launcher, env).unwrap();
        let proton = Proton::default();
        let existing = |name: &str, launch_options: &str| ShortcutInfo {
            appid: 1,
            name: name.into(),
            exe: current.exe.clone(),
            launch_options: launch_options.into(),
        };

        assert_eq!(
            outdated(
                &row,
                &existing(&row.name, &current.launch_options),
                env,
                &proton
            ),
            None
        );
        assert_eq!(
            outdated(
                &row,
                &existing(&row.name, "run --code WoWF --process Wow"),
                env,
                &proton
            ),
            Some("settings"),
            "made by an older version"
        );
        let mut changed = row.clone();
        changed.settings.startup_wait = Some(300);
        assert_eq!(
            outdated(
                &changed,
                &existing(&row.name, &current.launch_options),
                env,
                &proton
            ),
            Some("settings"),
            "advanced settings changed"
        );
        assert_eq!(
            outdated(
                &row,
                &existing("WoW Forever", &current.launch_options),
                env,
                &proton
            ),
            Some("rename")
        );
        // A name the user picked isn't an old default, so it's kept.
        assert_eq!(
            outdated(
                &row,
                &existing("My WoW", &current.launch_options),
                env,
                &proton
            ),
            None
        );
    }

    /// A stand-in Battle.net in a Proton prefix whose folder is named `prefix` (a shortcut's
    /// appid there marks that shortcut as the prefix's owner).
    fn fake_bnet(prefix: &str) -> BnetEnv {
        BnetEnv {
            bnet_exe: PathBuf::from(format!(
                "/compat/{prefix}/pfx/drive_c/Program Files (x86)/Battle.net/Battle.net.exe"
            )),
            product_db: PathBuf::new(),
            compatdata: Some(PathBuf::from(format!("/compat/{prefix}"))),
        }
    }

    /// The whole save, against a Steam folder made up in a temporary directory: add, change
    /// settings, rename, remove, and the Proton prefix's owner surviving a remove.
    #[test]
    fn save_end_to_end() {
        let root = std::env::temp_dir().join(format!("bnet-launcher-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let steam = SteamInstall {
            root: root.join("steam"),
            flatpak: false,
        };
        let path = steam.root.join("userdata/1/config/shortcuts.vdf");
        let launcher = root.join("bnet-launcher.exe");
        // Windows shortcuts don't use Battle.net's location; Linux ones need it.
        let none = fake_bnet("none");
        let env = Some(&none);
        let apply = |env: Option<&BnetEnv>, changes: &Changes| {
            apply(&steam, &path, env, changes, Some(&launcher), false).unwrap()
        };
        let ours = || {
            let mut v: Vec<_> = Shortcuts::load(&path)
                .unwrap()
                .entries()
                .into_iter()
                .filter(|s| s.is_ours())
                .collect();
            v.sort_by(|a, b| a.name.cmp(&b.name));
            v
        };

        // A shortcut the user made themselves, already in the file.
        let mut s = Shortcuts::load(&path).unwrap();
        s.upsert(&steam::NewShortcut {
            name: "Some Other Game".into(),
            code: String::new(),
            exe: "\"C:\\Games\\other.exe\"".into(),
            start_dir: "\"C:\\Games\\\"".into(),
            icon: String::new(),
            launch_options: String::new(),
            old_names: Vec::new(),
        });
        s.save(&path).unwrap();

        // Add two games.
        let wow = wowf();
        let mut hs = wowf();
        (hs.name, hs.code, hs.processes, hs.game_dirs) = (
            "Hearthstone".into(),
            "WTCG".into(),
            vec!["Hearthstone".into()],
            Vec::new(),
        );
        let applied = apply(
            env,
            &Changes {
                add: vec![&wow, &hs],
                ..Default::default()
            },
        );
        assert_eq!(
            applied,
            ["Added World of Warcraft: Forever", "Added Hearthstone"]
        );
        let added = ours();
        assert_eq!(added.len(), 2);
        let wow_id = added[1].appid;
        // Windows runs the launcher directly; Linux runs Battle.net through Proton, wrapped by it.
        let expected = build_shortcut(&wow, &launcher, env).unwrap();
        assert_eq!(added[1].launch_options, expected.launch_options);
        assert_eq!(added[1].exe, expected.exe);
        assert!(added[1].launch_options.contains(&run_args(&wow)));

        // Change a game's settings: the same shortcut is rewritten in place.
        let mut slow = wow.clone();
        slow.settings.startup_wait = Some(300);
        apply(
            env,
            &Changes {
                update: vec![&slow],
                ..Default::default()
            },
        );
        let updated = ours();
        assert_eq!(updated.len(), 2);
        assert_eq!(updated[1].appid, wow_id, "kept its ID (artwork, layout)");
        assert!(updated[1].launch_options.contains("--startup-wait 300"));

        // Remove one: the other and the user's own shortcut stay.
        let applied = apply(
            env,
            &Changes {
                remove: vec![&hs],
                ..Default::default()
            },
        );
        assert_eq!(applied, ["Removed Hearthstone"]);
        assert_eq!(ours().len(), 1);
        let all = Shortcuts::load(&path).unwrap().entries();
        assert!(all.iter().any(|s| s.name == "Some Other Game"));

        // The shortcut whose Proton prefix holds Battle.net is never removed.
        let owner = fake_bnet(&wow_id.to_string());
        let applied = apply(
            Some(&owner),
            &Changes {
                remove: vec![&wow],
                ..Default::default()
            },
        );
        assert!(
            applied[0].starts_with("Kept World of Warcraft"),
            "{:?}",
            applied
        );
        assert_eq!(ours().len(), 1);

        // Every save left a backup of the file it replaced.
        let backups = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name() != "shortcuts.vdf")
            .count();
        assert_eq!(backups, 4);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn remembers_which_battlenet() {
        let envs = [fake_bnet("1"), fake_bnet("2"), fake_bnet("3")];
        let mut config = Config::default();
        assert_eq!(pick_env(&envs, &config, &[]), 0);
        let shortcut = ShortcutInfo {
            appid: 1,
            name: "WoW".into(),
            exe: quoted_path(&envs[1].bnet_exe),
            launch_options: "bnet-launcher run --code WoW".into(),
        };
        let shortcuts = [shortcut];
        assert_eq!(
            pick_env(&envs, &config, &shortcuts),
            1,
            "the one the shortcuts use"
        );
        config.bnet_exe = envs[2].bnet_exe.display().to_string();
        assert_eq!(pick_env(&envs, &config, &shortcuts), 2, "the one chosen");
    }

    #[cfg(unix)]
    mod linux {
        use super::*;

        /// Steam's settings with these Proton versions set.
        fn settings(tools: &[(u32, &str)]) -> String {
            let mut node = crate::vdf_text::parse("").unwrap();
            let mut map = &mut node;
            for key in [
                "InstallConfigStore",
                "Software",
                "Valve",
                "Steam",
                "CompatToolMapping",
            ] {
                map = map.child_map(key);
            }
            for (appid, tool) in tools {
                map.child_map(&appid.to_string())
                    .set("name", crate::vdf_text::Node::Str(tool.to_string()));
            }
            crate::vdf_text::serialize(&node)
        }

        fn steam_with(name: &str, config_vdf: &str) -> (SteamInstall, PathBuf) {
            let root =
                std::env::temp_dir().join(format!("bnet-launcher-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join("config")).unwrap();
            std::fs::write(root.join("config/config.vdf"), config_vdf).unwrap();
            let path = root.join("userdata/1/config/shortcuts.vdf");
            (
                SteamInstall {
                    root,
                    flatpak: false,
                },
                path,
            )
        }

        fn add<'a>(row: &'a GameRow) -> Changes<'a> {
            Changes {
                add: vec![row],
                ..Default::default()
            }
        }

        #[test]
        fn proton_follows_battlenets_shortcut() {
            let (steam, path) = steam_with("proton", &settings(&[(7, "GE-Proton10-1")]));
            let env = fake_bnet("7");
            let launcher = installed_exe_path().unwrap();
            let row = wowf();
            let save =
                |c: &Changes| apply(&steam, &path, Some(&env), c, Some(&launcher), true).unwrap();
            let state = || {
                let entry = Shortcuts::load(&path).unwrap().entries().remove(0);
                let proton = Proton::load(&steam, Some(&env));
                outdated(&row, &entry, Some(&env), &proton)
            };
            save(&add(&row));
            let id = Shortcuts::load(&path).unwrap().entries()[0].appid;
            let tool = || steam::compat_tools(&steam.config_vdf()).unwrap()[&id].clone();
            assert_eq!((tool().as_str(), state()), ("GE-Proton10-1", None));

            // The player moves Battle.net to a newer version: the game has to follow.
            std::fs::write(
                steam.config_vdf(),
                settings(&[(7, "GE-Proton11-1"), (id, "GE-Proton10-1")]),
            )
            .unwrap();
            assert_eq!(state(), Some("proton"));
            save(&Changes {
                update: vec![&row],
                ..Default::default()
            });
            assert_eq!((tool().as_str(), state()), ("GE-Proton11-1", None));
            std::fs::remove_dir_all(&steam.root).unwrap();
        }

        #[test]
        fn a_missing_proton_version_stays_to_be_fixed() {
            // Laid out unlike Steam does it, so it must be left alone.
            let odd = settings(&[(7, "GE-Proton10-1")]).replace('\t', "  ");
            let (steam, path) = steam_with("odd", &odd);
            let env = fake_bnet("7");
            let launcher = installed_exe_path().unwrap();
            let row = wowf();
            let done = apply(&steam, &path, Some(&env), &add(&row), Some(&launcher), true).unwrap();
            assert!(
                done[1].contains("Proton versions weren't set"),
                "{:?}",
                done
            );
            let entry = Shortcuts::load(&path).unwrap().entries().remove(0);
            let state = || outdated(&row, &entry, Some(&env), &Proton::load(&steam, Some(&env)));
            assert_eq!(state(), Some("proton"), "offered again");
            // Setting it in Steam settles it.
            let set = settings(&[(7, "GE-Proton10-1"), (entry.appid, "GE-Proton10-1")]);
            std::fs::write(steam.config_vdf(), set).unwrap();
            assert_eq!(state(), None);
            std::fs::remove_dir_all(&steam.root).unwrap();
        }

        /// Only what decides whether a shortcut is kept: a real uninstall would delete this
        /// computer's copy of the app.
        #[test]
        fn an_installers_prefix_is_noticed() {
            let (steam, _) = steam_with("prefix", &settings(&[]));
            assert!(!steam.has_prefix(9));
            std::fs::create_dir_all(steam.root.join("steamapps/compatdata/9/pfx/drive_c")).unwrap();
            assert!(steam.has_prefix(9));
            std::fs::remove_dir_all(&steam.root).unwrap();
        }
    }
}
