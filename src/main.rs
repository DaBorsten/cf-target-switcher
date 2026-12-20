//! cf-ts – interactively switch Cloud Foundry org and space without logging in again.
//!
//! Fetches orgs and spaces via `cf curl` (v3 API JSON), shows a fuzzy
//! picker and then runs `cf target -o ORG -s SPACE`.

use anyhow::{bail, Context, Result};
use console::{Style, Term};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::terminal;
use dialoguer::theme::{ColorfulTheme, Theme};
use fuzzy_matcher::{skim::SkimMatcherV2, FuzzyMatcher};
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{exit, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const USAGE: &str = "\
Interactively switch Cloud Foundry org and space.

Usage: cf-ts [OPTIONS]
       cf-ts update

Lists your orgs and spaces via `cf curl`, lets you fuzzy-pick one and
runs `cf target -o ORG -s SPACE`. Requires the cf CLI; without an active
login, it logs you in first, with a one-time passcode (SSO).

Press Tab on an org to make it a favorite and give it a name of your own.
Favorites are listed first, as \"★ NAME (ORG)\".

Press Tab on a space to save the org and space together as a target with
a name of your own. Saved targets are listed above the orgs, as
\"◆ NAME (ORG / SPACE)\", and switch to both at once.

Press Esc in the space list to go back to the orgs, and Esc there to quit.

Commands:
  update          Update cf-ts to the latest release, if there is a newer one

Options:
  -p, --password  Log in with email and password instead of SSO
  -h, --help      Print help
  -V, --version   Print version";

#[derive(Deserialize)]
struct Page {
    resources: Vec<Resource>,
    pagination: Pagination,
}

#[derive(Deserialize)]
struct Pagination {
    next: Option<Link>,
}

#[derive(Deserialize)]
struct Link {
    href: String,
}

#[derive(Deserialize, Clone)]
struct Resource {
    guid: String,
    name: String,
}

/// Current target from the cf config, used to preselect the picker.
#[derive(Deserialize, Default)]
struct CfConfig {
    /// API endpoint, e.g. `https://api.cf.example.com`.
    #[serde(rename = "Target", default)]
    api: String,
    /// Login server, e.g. `https://login.cf.example.com`.
    #[serde(rename = "AuthorizationEndpoint", default)]
    login: String,
    #[serde(rename = "OrganizationFields", default)]
    org: Target,
    #[serde(rename = "SpaceFields", default)]
    space: Target,
}

#[derive(Deserialize, Default)]
struct Target {
    #[serde(rename = "GUID", default)]
    guid: String,
    #[serde(rename = "Name", default)]
    name: String,
}

/// The directory cf keeps its `.cf` in: `$CF_HOME`, otherwise the home
/// directory, looked up the way cf does it (`util/configv3` in its source).
fn cf_home() -> Option<PathBuf> {
    let var = |name: &str| std::env::var_os(name).filter(|s| !s.is_empty());
    if let Some(home) = var("CF_HOME") {
        return Some(home.into());
    }
    // Windows: HOMEDRIVE + HOMEPATH, which can be another place than
    // USERPROFILE (a network drive, say). HOME, as Git Bash sets it, is not
    // looked at.
    #[cfg(windows)]
    {
        let mut home = var("HOMEDRIVE").unwrap_or_default();
        home.push(var("HOMEPATH").unwrap_or_default());
        Some(home)
            .filter(|home| !home.is_empty())
            .or_else(|| var("USERPROFILE"))
            .map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        var("HOME").map(PathBuf::from)
    }
}

fn read_config() -> CfConfig {
    cf_home()
        .map(|h| h.join(".cf").join("config.json"))
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Names the user gave to their favorite orgs and saved targets.
#[derive(Serialize, Deserialize, Default)]
struct Favorites {
    /// Favorite orgs, keyed by org name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    orgs: BTreeMap<String, String>,
    /// Saved org and space combinations, keyed by org name, then space name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    targets: BTreeMap<String, BTreeMap<String, String>>,
}

/// Favorites per API endpoint: the same org name can exist on several.
type AllFavorites = BTreeMap<String, Favorites>;

fn favorites_path() -> Option<PathBuf> {
    cf_home().map(|h| h.join(".cf").join("cf-ts.json"))
}

/// The favorites file as it is; none at all is the same as an empty one.
fn read_favorites() -> Result<AllFavorites> {
    let Some(path) = favorites_path() else {
        return Ok(AllFavorites::default());
    };
    match std::fs::read_to_string(&path) {
        Ok(s) => serde_json::from_str(&s)
            .with_context(|| format!("invalid favorites file {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(AllFavorites::default()),
        Err(e) => Err(e).with_context(|| format!("failed to read {}", path.display())),
    }
}

/// The favorites to start with. A file that cannot be used is no reason not
/// to switch targets: it costs the favorites, with a warning.
fn load_favorites() -> AllFavorites {
    let error = match read_favorites() {
        Ok(all) => return all,
        Err(e) => e,
    };
    eprintln!("warning: {error:#}; going on without favorites");
    // Out of the way, so that saving a favorite does not overwrite a file
    // that can still be repaired by hand.
    if let Some(path) = favorites_path().filter(|_| error.is::<serde_json::Error>()) {
        let backup = path.with_extension("json.bak");
        if std::fs::rename(&path, &backup).is_ok() {
            eprintln!("warning: moved it to {}", backup.display());
        }
    }
    AllFavorites::default()
}

fn save_favorites(favorites: &mut AllFavorites) -> Result<()> {
    // Drop whatever became empty by removing the last name in it.
    for f in favorites.values_mut() {
        f.targets.retain(|_, spaces| !spaces.is_empty());
    }
    favorites.retain(|_, f| !f.orgs.is_empty() || !f.targets.is_empty());

    let path = favorites_path().context("cannot find your home directory")?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Written next to the file and then renamed over it: cut short, a write
    // straight to the file would leave half of one behind.
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let json = serde_json::to_string_pretty(favorites)? + "\n";
    let _ = std::fs::remove_file(&tmp);
    // `create_new` never writes through a symlink that is already there.
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .and_then(|mut file| file.write_all(json.as_bytes()))
        .and_then(|_| std::fs::rename(&tmp, &path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written.with_context(|| format!("failed to write {}", path.display()))
}

/// Keeps other cf-ts from changing the favorites until the file returned is
/// dropped. It is a file of its own, as the favorites file gets replaced.
fn lock_favorites() -> Result<std::fs::File> {
    let path = favorites_path()
        .context("cannot find your home directory")?
        .with_extension("lock");
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Not just to append: Windows gives no lock on a file opened for that.
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("failed to open {}", path.display()))?;
    // Some network file systems have no locks. Changes made at the same
    // moment can get lost there, but the file stays whole.
    let _ = lock.lock();
    Ok(lock)
}

/// Applies `edit` to the favorites of the API endpoint `api` and saves them.
fn edit_favorites(
    all: &mut AllFavorites,
    api: &str,
    edit: impl FnOnce(&mut Favorites),
) -> Result<()> {
    // Read again first: another cf-ts may have saved changes of its own
    // since, and they would be lost by writing what was read at the start.
    // A file that cannot be read by now is an error, not to be overwritten.
    let _lock = lock_favorites()?;
    *all = read_favorites()?;
    edit(all.entry(api.to_string()).or_default());
    save_favorites(all)
}

/// cf has no usable session. `run` answers this with `cf login`; where it
/// cannot, the message says how to log in.
#[derive(Debug)]
struct NeedsLogin(String);

impl std::fmt::Display for NeedsLogin {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(
            f,
            "{}\n\nLog in first, then run cf-ts again:\n  cf login          (or: cf login --sso)",
            self.0
        )
    }
}

impl std::error::Error for NeedsLogin {}

/// Turns cf's auth-related failures into a short reason.
fn login_hint(msg: &str) -> Option<&'static str> {
    let m = msg.to_lowercase();
    if m.contains("no api endpoint set") {
        Some("No Cloud Foundry API endpoint set.")
    } else if m.contains("not logged in") {
        Some("Not logged in to Cloud Foundry.")
    } else if m.contains("token expired")
        || m.contains("was revoked")
        || m.contains("log back in")
        || m.contains("invalid_token")
        || m.contains("invalid auth token")
        || m.contains("cf-notauthenticated")
        || m.contains("authentication error")
    {
        Some("Your Cloud Foundry session has expired.")
    } else {
        None
    }
}

/// The error for a failed cf call: `NeedsLogin` if `msg` is an auth failure,
/// otherwise `other`.
fn cf_error(msg: &str, other: impl FnOnce() -> String) -> anyhow::Error {
    match login_hint(msg) {
        Some(reason) => NeedsLogin(reason.to_string()).into(),
        None => anyhow::anyhow!(other()),
    }
}

/// How long a cf call with its output captured may take. cf itself waits
/// without end for a server that accepts the connection but never answers.
const CF_TIMEOUT: Duration = Duration::from_secs(120);

/// For `capture`, where nothing but the end of cf-ts stops the call.
static NOT_CANCELLED: AtomicBool = AtomicBool::new(false);

/// Set once cf-ts is about to end, for `capture` to stop its cf.
static QUITTING: AtomicBool = AtomicBool::new(false);

/// Read-locked by `capture` for as long as its cf runs.
static RUNNING: RwLock<()> = RwLock::new(());

/// Ends cf-ts from wherever it is, as Ctrl+C does. A cf still running is
/// stopped first: it would outlive cf-ts and could write back an old target
/// over one set by hand right after.
fn quit() -> ! {
    close_picker();
    restore_terminal();
    QUITTING.store(true, Ordering::SeqCst);
    // Held until the end, so that no other cf is started either.
    let _ended = RUNNING.write();
    exit(130);
}

/// Runs cf with `input` as its stdin and returns its output. cf is killed
/// when `cancel` is set, cf-ts ends or `timeout` is over. That does its
/// config no harm: cf replaces the file as a whole.
fn capture(
    cmd: &mut Command,
    input: &str,
    cancel: &AtomicBool,
    timeout: Duration,
) -> Result<Output> {
    let _running = RUNNING.read().unwrap_or_else(|e| e.into_inner());
    let cancelled = || cancel.load(Ordering::SeqCst) || QUITTING.load(Ordering::SeqCst);
    if cancelled() {
        bail!("cancelled");
    }
    let mut cf = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to start cf – is the cf CLI on your PATH?")?;
    // Dropped right after, so cf never waits for more. A failed write means
    // cf is gone already, and its output says why.
    if let Some(mut stdin) = cf.stdin.take() {
        let _ = stdin.write_all(input.as_bytes());
    }
    let (mut stdout, mut stderr) = (cf.stdout.take().unwrap(), cf.stderr.take().unwrap());
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let stderr = std::thread::spawn(move || {
            let mut buf = Vec::new();
            stderr.read_to_end(&mut buf).map(|_| buf)
        });
        let mut buf = Vec::new();
        let stdout = stdout.read_to_end(&mut buf).map(|_| buf);
        let _ = tx.send((stdout, stderr.join().unwrap()));
    });

    let deadline = Instant::now() + timeout;
    let (stdout, stderr) = loop {
        if let Ok(output) = rx.recv_timeout(Duration::from_millis(20)) {
            break output;
        }
        let cancelled = cancelled();
        if cancelled || Instant::now() >= deadline {
            let _ = cf.kill();
            // shortcut: if `cf` is a wrapper, the real one can outlive it and
            // gets 2 s to end; kill the process tree if that is not enough.
            let _ = rx.recv_timeout(Duration::from_secs(2));
            let _ = cf.wait();
            match cancelled {
                true => bail!("cancelled"),
                false => bail!("cf did not finish within {} seconds", timeout.as_secs()),
            }
        }
    };
    Ok(Output {
        status: cf.wait()?,
        stdout: stdout?,
        stderr: stderr?,
    })
}

/// stdout and stderr of a cf call, without cf's bare "FAILED" line.
fn combined_output(out: &std::process::Output) -> String {
    [
        String::from_utf8_lossy(&out.stdout).trim().to_string(),
        String::from_utf8_lossy(&out.stderr).trim().to_string(),
    ]
    .into_iter()
    .filter(|s| !s.is_empty() && s != "FAILED")
    .collect::<Vec<_>>()
    .join("\n")
}

/// The reason a `cf login` / `cf auth` failed, without the prompts, endpoint
/// info and "Not logged in" lines cf prints around it.
fn login_failure(msg: &str) -> String {
    let lines: Vec<&str> = msg
        .lines()
        .map(
            |line| match line.starts_with("Temporary Authentication Code") {
                // The prompt has no newline, so the next output follows it.
                true => line.rsplit_once("): ").map_or("", |(_, rest)| rest),
                false => line,
            },
        )
        .map(str::trim)
        .filter(|line| {
            !line.is_empty()
                && ![
                    "API endpoint:",
                    "API version:",
                    "Not logged in",
                    "Authenticating",
                    "FAILED",
                ]
                .iter()
                .any(|noise| line.starts_with(noise))
        })
        .collect();
    if lines.is_empty() {
        msg.to_string()
    } else {
        lines.join("\n")
    }
}

/// Fails with a login hint if cf has no usable token.
fn check_login() -> Result<()> {
    let out = capture(
        Command::new("cf").arg("oauth-token"),
        "",
        &NOT_CANCELLED,
        CF_TIMEOUT,
    )?;
    if !out.status.success() {
        let msg = combined_output(&out);
        let reason = match login_hint(&msg) {
            Some(reason) => reason.to_string(),
            None => format!("cf has no valid session:\n{msg}"),
        };
        bail!(NeedsLogin(reason));
    }
    Ok(())
}

/// An org, and a space if there is one, that `cf login` can be told to
/// target: what was targeted before, otherwise a saved target or favorite.
fn known_target<'a>(
    config: &'a CfConfig,
    favorites: Option<&'a Favorites>,
) -> Option<(&'a str, Option<&'a str>)> {
    if !config.org.name.is_empty() {
        let space = Some(config.space.name.as_str()).filter(|s| !s.is_empty());
        return Some((&config.org.name, space));
    }
    let favorites = favorites?;
    let saved = favorites.targets.iter().find_map(|(org, spaces)| {
        let space = spaces.keys().next()?;
        Some((org.as_str(), Some(space.as_str())))
    });
    saved.or_else(|| favorites.orgs.keys().next().map(|org| (org.as_str(), None)))
}

/// Runs `cf login` in the terminal. With a `target` passed along, cf does
/// not ask for an org, and with a space in it not for a space either: the
/// picker does that.
fn cf_login(sso: bool, target: Option<(&str, Option<&str>)>) -> Result<()> {
    let mut args = vec!["login"];
    if sso {
        args.push("--sso");
    }
    if let Some((org, space)) = target {
        args.extend(["-o", org]);
        if let Some(space) = space {
            args.extend(["-s", space]);
        }
    }
    // Whether it worked shows when the orgs are fetched again.
    Command::new("cf")
        .args(&args)
        .status()
        .context("failed to start cf – is the cf CLI on your PATH?")?;
    eprintln!();
    Ok(())
}

/// Logs in without leaving cf-ts: with a one-time passcode (SSO), or with
/// `password` by email and password.
fn login(
    config: &CfConfig,
    favorites: Option<&Favorites>,
    reason: &NeedsLogin,
    password: bool,
) -> Result<()> {
    eprintln!("{} Logging in…\n", reason.0);
    let target = known_target(config, favorites);
    // `cf auth` needs an API endpoint; `cf login` asks for one.
    if config.api.is_empty() {
        return cf_login(!password, target);
    }
    let theme = ColorfulTheme::default();
    const TRIES: usize = 3;
    if !password {
        // A one-time passcode is something only `cf login` can take, and it
        // goes on to ask for an org and space. It can run out of sight, with
        // the passcode as the answer to its first question and an empty line
        // to the others: that targets nothing.
        if config.login.is_empty() {
            return cf_login(true, target);
        }
        eprintln!("API endpoint: {}", config.api);
        eprintln!("Get a passcode at {}/passcode", config.login);
        for attempt in 1..=TRIES {
            let passcode = dialoguer::Password::with_theme(&theme)
                .with_prompt("Temporary Authentication Code")
                .interact()?;
            // Through stdin: arguments are visible to other processes.
            let out = capture(
                Command::new("cf").args(["login", "--sso"]),
                &format!("{}\n\n\n", passcode.trim()),
                &NOT_CANCELLED,
                CF_TIMEOUT,
            )?;
            // cf may exit non-zero over the unanswered questions although
            // the login itself worked.
            if out.status.success() || check_login().is_ok() {
                eprintln!();
                return Ok(());
            }
            let msg = login_failure(&combined_output(&out));
            if attempt == TRIES {
                bail!("login failed:\n{msg}");
            }
            eprintln!("{msg}\n");
        }
        unreachable!()
    }
    eprintln!("API endpoint: {}", config.api);

    // Asked for here and handed to `cf auth`, which, unlike `cf login`, does
    // not go on to ask for an org and space.
    for attempt in 1..=TRIES {
        let email: String = dialoguer::Input::with_theme(&theme)
            .with_prompt("Email")
            .interact_text()?;
        let email = email.trim();
        let password = dialoguer::Password::with_theme(&theme)
            .with_prompt("Password")
            .interact()?;

        // Through the environment: arguments are visible to other processes.
        let out = capture(
            Command::new("cf")
                .arg("auth")
                .env("CF_USERNAME", email)
                .env("CF_PASSWORD", password),
            "",
            &NOT_CANCELLED,
            CF_TIMEOUT,
        )?;
        if out.status.success() {
            eprintln!();
            return Ok(());
        }
        let msg = login_failure(&combined_output(&out));
        if attempt == TRIES {
            bail!("login failed:\n{msg}");
        }
        eprintln!("{msg}\n");
    }
    unreachable!()
}

fn cf_curl(path: &str, cancel: &AtomicBool) -> Result<Page> {
    let out = capture(
        Command::new("cf").args(["curl", path]),
        "",
        cancel,
        CF_TIMEOUT,
    )
    .with_context(|| format!("cf curl {path} failed"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let msg = combined_output(&out);
    if !out.status.success() {
        return Err(cf_error(&msg, || format!("cf curl {path} failed:\n{msg}")));
    }
    let value: serde_json::Value = match serde_json::from_str(&stdout) {
        Ok(v) => v,
        Err(e) => {
            if let Some(reason) = login_hint(&msg) {
                bail!(NeedsLogin(reason.to_string()));
            }
            // Some cf versions exit 0 with an empty body when the session is
            // gone; ask cf directly whether we still have a valid token.
            if stdout.trim().is_empty() {
                check_login()?;
            }
            bail!("unexpected response from cf curl {path}: {e}\n{msg}");
        }
    };
    if let Some(errors) = value.get("errors") {
        let errors = errors.to_string();
        return Err(cf_error(&errors, || {
            format!("API error for {path}: {errors}")
        }));
    }
    Ok(serde_json::from_value(value)?)
}

/// Fetches all pages of a v3 list endpoint.
fn list_all(first: &str, cancel: &AtomicBool) -> Result<Vec<Resource>> {
    let mut items = Vec::new();
    let mut seen = HashSet::new();
    let mut next = Some(first.to_string());
    while let Some(path) = next {
        // Pages that link back to an earlier one would never end.
        if !seen.insert(path.clone()) {
            bail!("the API lists the page {path} twice");
        }
        let page = cf_curl(&path, cancel)?;
        items.extend(page.resources);
        // `next.href` is a full URL, cf curl only needs the path.
        next = page.pagination.next.map(|l| match l.href.find("/v3/") {
            Some(i) => l.href[i..].to_string(),
            None => l.href,
        });
    }
    Ok(items)
}

const FAVORITE: char = '★';
const TARGET: char = '◆';

/// Named items first (by their own name), then the rest by their real name.
fn sort_named(items: &mut [Resource], names: &BTreeMap<String, String>) {
    items.sort_by_cached_key(|r| match names.get(&r.name) {
        Some(name) => (0, name.to_lowercase()),
        None => (1, r.name.to_lowercase()),
    });
}

/// Picker labels: `MARK NAME (ITEM)` for named items. With `indent`, the
/// other items line up below the marked ones.
fn labels(
    items: &[Resource],
    names: &BTreeMap<String, String>,
    mark: char,
    indent: bool,
) -> Vec<String> {
    items
        .iter()
        .map(|r| match names.get(&r.name) {
            Some(name) => format!("{mark} {name} ({})", r.name),
            None if indent => format!("  {}", r.name),
            None => r.name.clone(),
        })
        .collect()
}

enum Picked {
    Item(usize),
    /// Tab was pressed on this item to edit its name.
    Tab(usize),
    Cancelled,
}

/// Whether the alternate screen is open, for `close_picker`.
static PICKER_OPEN: AtomicBool = AtomicBool::new(false);

/// The "Prompt: item" lines of what was picked so far. They are shown on the
/// main screen once the alternate screen is left.
static PICKED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Switches to the alternate screen, unless it is open already. It stays
/// open from the first picker until `close_picker`: leaving it between two
/// pickers would let the main screen flash up in between.
fn open_picker(term: &Term) -> Result<()> {
    if PICKER_OPEN.load(Ordering::SeqCst) {
        return Ok(());
    }
    // Asked for while still on the main screen, and only for its side
    // effect: once the terminal was resized with a picker open, Windows
    // (ConPTY) no longer knows where the main screen's cursor is. Until it
    // was asked there, every look at the size from the alternate screen
    // takes half a second, and the picker draws and reads keys that slowly.
    let _ = term.size();
    // The Windows console only reads escape sequences once it is told to,
    // which `console` does when it first colors something: too late for the
    // one below, and never with NO_COLOR set.
    #[cfg(windows)]
    let _ = crossterm::ansi_support::supports_ansi();
    term.write_str("\x1b[?1049h")?;
    PICKER_OPEN.store(true, Ordering::SeqCst);
    Ok(())
}

/// Puts the terminal back the way the picker found it. Does no harm
/// without a picker open, so it is also what Ctrl+C runs.
fn close_picker() {
    let term = Term::stderr();
    if PICKER_OPEN.swap(false, Ordering::SeqCst) {
        let _ = terminal::disable_raw_mode();
        let _ = term.write_str("\x1b[?1049l");
    }
    // Not into a file or pipe that stderr was sent to.
    if term.is_term() {
        let _ = term.show_cursor();
    }
}

/// The terminal's settings as cf-ts found them, for Ctrl+C to put back.
#[cfg(unix)]
static TERMIOS: std::sync::OnceLock<libc::termios> = std::sync::OnceLock::new();

#[cfg(unix)]
fn save_terminal() {
    let mut termios = std::mem::MaybeUninit::uninit();
    // Fails if stdin is not a terminal: nothing to put back then.
    if unsafe { libc::tcgetattr(libc::STDIN_FILENO, termios.as_mut_ptr()) } == 0 {
        let _ = TERMIOS.set(unsafe { termios.assume_init() });
    }
}

#[cfg(unix)]
fn restore_terminal() {
    if let Some(termios) = TERMIOS.get() {
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, termios) };
    }
}

// Windows prompts for a password without changing the console mode.
#[cfg(not(unix))]
fn save_terminal() {}

#[cfg(not(unix))]
fn restore_terminal() {}

/// Fails where the picker could not be used, before anything else is done.
fn check_terminal() -> Result<()> {
    if !std::io::stderr().is_terminal() {
        bail!("cf-ts shows its picker on stderr, which is not a terminal");
    }
    // mintty, the terminal of Git Bash, talks to programs through pipes
    // unless it runs them in a pseudo console. Rust tells such a pipe from
    // others, but keys pressed never reach the Windows console that
    // crossterm reads them from.
    #[cfg(windows)]
    {
        use crossterm::tty::IsTty;
        let stdin = std::io::stdin();
        if stdin.is_terminal() && !stdin.is_tty() {
            bail!(
                "this terminal (mintty, as Git Bash uses it) has no Windows console to read keys from.\n\
                 Run `winpty cf-ts` instead, or use Windows Terminal or the terminal of VS Code."
            );
        }
    }
    Ok(())
}

/// Whether `key` was pressed with Ctrl, as a shortcut. AltGr comes as
/// Ctrl+Alt on Windows, so only Ctrl alone is one and not text.
fn ctrl(key: &KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL) && !key.modifiers.contains(KeyModifiers::ALT)
}

/// Waits in raw mode for a key. `None` if the terminal changed its size
/// instead: what is on it has to be drawn again then. Not every terminal
/// reports that as an event, hence the look at the size in between.
fn read_key(term: &Term) -> Result<Option<KeyEvent>> {
    let size = term.size();
    loop {
        if !event::poll(Duration::from_millis(100))? {
            if term.size() != size {
                return Ok(None);
            }
            continue;
        }
        match event::read()? {
            // In raw mode Ctrl+C is a key like any other.
            Event::Key(key) if ctrl(&key) && key.code == KeyCode::Char('c') => {
                quit();
            }
            Event::Key(key) if key.kind != KeyEventKind::Release => return Ok(Some(key)),
            Event::Resize(..) => return Ok(None),
            _ => {}
        }
    }
}

/// Leaves the alternate screen for good and shows what was picked.
fn finish_picker() -> Result<()> {
    close_picker();
    let term = Term::stderr();
    for line in PICKED.lock().unwrap().drain(..) {
        term.write_line(&line)?;
    }
    Ok(())
}

/// Fuzzy picker in the style of dialoguer's `FuzzySelect`, which has no way
/// to bind an extra key. Tab returns `Picked::Tab`; `keys` says in a line
/// below the list what the extra keys do.
///
/// The picker is drawn on the terminal's alternate screen: redrawing in
/// place among the scrollback leaves copies behind once the terminal is
/// resized. The picker stays on it as it was until the next one draws over
/// it; the picked item is shown by `finish_picker` on the main screen, as a
/// line of its own.
///
/// `search` is the filter text: what it holds is there from the start, and
/// what was typed is left in it, so a picker can be shown again as it was.
fn pick(
    prompt: &str,
    names: &[String],
    default: usize,
    keys: &str,
    search: &mut String,
) -> Result<Picked> {
    let term = Term::stderr();
    open_picker(&term)?;
    let _ = term.hide_cursor();
    // Raw mode, for crossterm's events: unlike `Term::read_key` they also
    // tell when the terminal was resized.
    let picked = terminal::enable_raw_mode()
        .map_err(Into::into)
        .and_then(|_| pick_on(&term, prompt, names, default, keys, search));
    let _ = terminal::disable_raw_mode();
    if let Ok(Picked::Item(i)) = picked {
        let mut line = String::new();
        ColorfulTheme::default().format_input_prompt_selection(
            &mut line,
            prompt,
            names[i].trim_start(),
        )?;
        PICKED.lock().unwrap().push(line);
    }
    picked
}

/// Group of a picker label: saved targets, favorites, the rest.
fn group(label: &str) -> u8 {
    match label.chars().next() {
        Some(TARGET) => 0,
        Some(FAVORITE) => 1,
        _ => 2,
    }
}

/// Char index of the parenthesis that opens the `(ITEM)` at the end of a
/// label. It is the one matching the last `)`, as the item may have
/// parentheses of its own, like the user's name in front of it.
fn hint_start(text: &str) -> Option<usize> {
    let chars: Vec<char> = text.chars().collect();
    let mut depth = 0usize;
    for (idx, c) in chars.iter().enumerate().rev() {
        match c {
            ')' => depth += 1,
            '(' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

/// A picker row like `ColorfulTheme::format_fuzzy_select_prompt_item` draws
/// it, but with a leading favorite or target mark in a color of its own and
/// the `(ITEM)` behind a name of the user's own toned down.
fn format_item(
    theme: &ColorfulTheme,
    matcher: &SkimMatcherV2,
    text: &str,
    active: bool,
    search: &str,
) -> String {
    let mark = match text.chars().next() {
        Some(FAVORITE) => Some(Style::new().for_stderr().yellow()),
        Some(TARGET) => Some(Style::new().for_stderr().magenta()),
        _ => None,
    };
    let hint = mark.as_ref().and_then(|_| hint_start(text));
    // Char index of the `/` between org and space in there. It is not part
    // of either name, so it keeps the default color.
    let separator = text
        .rfind(" / ")
        .map(|at| text[..at].chars().count() + 1)
        .filter(|&at| hint.is_some_and(|hint| at > hint));
    let matched = matcher
        .fuzzy_indices(text, search)
        .map(|(_, indices)| indices)
        .unwrap_or_default();
    let prefix = match active {
        true => &theme.active_item_prefix,
        false => &theme.inactive_item_prefix,
    };

    let mut line = format!("{prefix} ");
    for (idx, c) in text.chars().enumerate() {
        let c = match matched.contains(&idx) {
            true => theme.fuzzy_match_highlight_style.apply_to(c).to_string(),
            false => c.to_string(),
        };
        match &mark {
            Some(style) if idx == 0 => line.push_str(&style.apply_to(c).to_string()),
            _ if separator == Some(idx) => line.push_str(&c),
            _ if hint.is_some_and(|at| idx >= at) => {
                line.push_str(&theme.hint_style.apply_to(c).to_string())
            }
            _ if active => line.push_str(&theme.active_item_style.apply_to(c).to_string()),
            _ => line.push_str(&c),
        }
    }
    line
}

/// The key help below a picker, toned down except for the `[Key]`s in it,
/// which become key caps: the name on a background, without the brackets.
fn format_hint(theme: &ColorfulTheme, text: &str) -> String {
    let cap = Style::new().for_stderr().reverse();
    let mut key: Option<String> = None;
    let mut hint = String::new();
    for c in text.chars() {
        match (c, &mut key) {
            ('[', None) => key = Some(String::new()),
            (']', Some(name)) => {
                hint.push_str(&cap.apply_to(format!(" {name} ")).to_string());
                key = None;
            }
            (_, Some(name)) => name.push(c),
            (_, None) => hint.push_str(&theme.hint_style.apply_to(c).to_string()),
        }
    }
    hint
}

fn pick_on(
    term: &Term,
    prompt: &str,
    names: &[String],
    default: usize,
    keys: &str,
    search: &mut String,
) -> Result<Picked> {
    let theme = ColorfulTheme::default();
    let matcher = SkimMatcherV2::default();
    // Shown behind the cursor while nothing is typed yet.
    let placeholder = theme.hint_style.apply_to("type to filter").to_string();
    // Indented like the items above it.
    let footer = format!("  {}", format_hint(&theme, keys));
    // Line between the groups, as wide as the longest label.
    let width = names
        .iter()
        .map(|n| console::measure_text_width(n))
        .max()
        .unwrap_or(0)
        .min((term.size().1 as usize).saturating_sub(3));
    let separator = Style::new()
        .for_stderr()
        .dim()
        .apply_to(format!("  {}", "─".repeat(width)))
        .to_string();

    // Row of the selected match. `default` is an item, and with a search
    // already there its row is only known once the matches are.
    let mut sel = 0;
    let mut preselect = Some(default);
    let mut top = 0;

    loop {
        // Matching items, best match first.
        let mut matches: Vec<(usize, i64)> = names
            .iter()
            .enumerate()
            .filter_map(|(i, name)| match search.is_empty() {
                true => Some((i, 0)),
                false => Some((i, matcher.fuzzy_match(name, search)?)),
            })
            .collect();
        matches.sort_by_key(|&(i, score)| (group(&names[i]), Reverse(score)));
        if let Some(item) = preselect.take() {
            sel = matches.iter().position(|&(i, _)| i == item).unwrap_or(0);
        }

        // Lines to draw: the matches, with `None` for a separator wherever
        // the group changes.
        let mut lines: Vec<Option<usize>> = Vec::new();
        for (row, &(i, _)) in matches.iter().enumerate() {
            if row > 0 && group(&names[i]) != group(&names[matches[row - 1].0]) {
                lines.push(None);
            }
            lines.push(Some(row));
        }

        // Leave room for the prompt line, the empty line and the footer.
        // Measured on every draw, as the terminal may have been resized.
        let rows = (term.size().0 as usize).max(4) - 3;
        // Scroll so the selected row stays visible.
        let sel_line = lines.iter().position(|l| *l == Some(sel)).unwrap_or(0);
        if sel_line < top {
            top = sel_line;
        } else if sel_line >= top + rows {
            top = sel_line + 1 - rows;
        }
        // No empty rows below the list while there are lines above it, as
        // after the terminal grew with the end of the list in view.
        top = top.min(lines.len().saturating_sub(rows));

        let mut prompt_line = String::new();
        theme.format_fuzzy_select_prompt(&mut prompt_line, prompt, search, search.len())?;
        if search.is_empty() {
            prompt_line.push_str(&placeholder);
        }
        let mut frame = vec![prompt_line];
        frame.extend(lines.iter().skip(top).take(rows).map(|line| match *line {
            Some(row) => {
                let name = &names[matches[row].0];
                format_item(&theme, &matcher, name, row == sel, search)
            }
            None => separator.clone(),
        }));
        frame.push(String::new());
        frame.push(footer.clone());

        // The whole frame in one write, from the top left corner. Lines are
        // cut to the terminal's width, as a wrapped one would push the frame
        // off the screen; the reset is for a style the cut left open.
        let cols = (term.size().1 as usize).max(1);
        let empty_line = frame.len() - 2;
        let frame: Vec<String> = frame
            .iter()
            .enumerate()
            .map(|(n, line)| {
                let line = console::truncate_str(line, cols, "…");
                let erase = match n {
                    // What an earlier frame left to the right of the line.
                    // Not behind a line as wide as the terminal: the cursor
                    // is still on its last character then, and erasing from
                    // there would take that one away.
                    _ if n < empty_line => match console::measure_text_width(&line) < cols {
                        true => "\x1b[K",
                        false => "",
                    },
                    // From the empty line on, all that is below: the footer
                    // is written onto an erased line and needs no more.
                    _ if n == empty_line => "\x1b[J",
                    _ => "",
                };
                format!("{line}\x1b[0m{erase}")
            })
            .collect();
        term.write_str(&format!("\x1b[H{}", frame.join("\r\n")))?;

        // A changed size has the frame drawn again right away.
        let Some(key) = read_key(term)? else { continue };
        let ctrl = ctrl(&key);

        match key.code {
            KeyCode::Esc => return Ok(Picked::Cancelled),
            KeyCode::Enter if !matches.is_empty() => return Ok(Picked::Item(matches[sel].0)),
            KeyCode::Tab if !matches.is_empty() => return Ok(Picked::Tab(matches[sel].0)),
            KeyCode::Up | KeyCode::BackTab if !matches.is_empty() => {
                sel = sel.checked_sub(1).unwrap_or(matches.len() - 1);
            }
            KeyCode::Down if !matches.is_empty() => {
                sel = (sel + 1) % matches.len();
            }
            KeyCode::Backspace => {
                search.pop();
                sel = 0;
            }
            KeyCode::Char(c) if !ctrl && !c.is_ascii_control() => {
                search.push(c);
                sel = 0;
            }
            _ => {}
        }
    }
}

/// One-line text input that leaves nothing on screen. `None` if cancelled
/// with Esc.
fn input(prompt: &str, initial: &str) -> Result<Option<String>> {
    let term = Term::stderr();
    let mut prefix = String::new();
    ColorfulTheme::default().format_input_prompt(&mut prefix, prompt, None)?;
    term.show_cursor()?;

    let mut text = initial.to_string();
    // Keys are read the way the picker reads them: one reader for both
    // loses none that were typed ahead, and tells when the terminal was
    // resized.
    terminal::enable_raw_mode()?;
    let mut ask = || -> Result<Option<String>> {
        loop {
            // In place of the picker it was asked from, and from the top
            // left corner each time: however the terminal wraps the line,
            // nothing of an earlier one is left.
            term.write_str(&format!("\x1b[H\x1b[J{prefix}{text}"))?;
            let Some(key) = read_key(&term)? else {
                continue;
            };
            match key.code {
                KeyCode::Esc => return Ok(None),
                KeyCode::Enter => return Ok(Some(text.clone())),
                KeyCode::Backspace => {
                    text.pop();
                }
                KeyCode::Char(c) if !ctrl(&key) && !c.is_ascii_control() => text.push(c),
                _ => {}
            }
        }
    };
    let result = ask();
    let _ = terminal::disable_raw_mode();
    let _ = term.write_str("\x1b[H\x1b[J");
    result
}

/// Asks for the user's own name for `what`, an org or an org and a space.
/// `None` if cancelled or left unchanged; an empty name means the entry
/// should be removed.
fn edit_name(what: &[&str], current: &str) -> Result<Option<String>> {
    let theme = ColorfulTheme::default();
    let plain = |text: &str| theme.prompt_style.apply_to(text).to_string();
    let colored = theme.prompt_style.clone().cyan();
    let what: Vec<String> = what
        .iter()
        .map(|name| colored.apply_to(name).to_string())
        .collect();
    let prompt = format!(
        "{}{} {}",
        plain("Name for "),
        what.join(&plain(" / ")),
        format_hint(&theme, "(empty: remove, [Esc] cancel)")
    );
    Ok(input(&prompt, current)?
        .map(|name| name.trim().to_string())
        .filter(|name| name != current))
}

/// Stores `name` under `key`; an empty name removes the entry.
fn set_name(names: &mut BTreeMap<String, String>, key: &str, name: String) {
    if name.is_empty() {
        names.remove(key);
    } else {
        names.insert(key.to_string(), name);
    }
}

/// A row of the first picker.
#[derive(PartialEq)]
enum Row {
    /// A saved org and space combination, by their names.
    Target { org: String, space: String },
    /// An org, by its GUID.
    Org(String),
}

/// What was chosen in the first picker.
enum First {
    Target { org: String, space: String },
    Org(Resource),
}

/// Rows of the first picker with their labels: saved targets (by their own
/// name), then the orgs in the given order.
fn first_rows(orgs: &[Resource], favorites: &Favorites) -> (Vec<Row>, Vec<String>) {
    let mut targets: Vec<(&String, &String, &String)> = favorites
        .targets
        .iter()
        // An org we cannot see (any more) cannot be targeted either.
        .filter(|(org, _)| orgs.iter().any(|o| &o.name == *org))
        .flat_map(|(org, spaces)| spaces.iter().map(move |(space, name)| (name, org, space)))
        .collect();
    targets.sort_by_cached_key(|(name, ..)| name.to_lowercase());

    let indent = !targets.is_empty() || orgs.iter().any(|o| favorites.orgs.contains_key(&o.name));
    let mut names: Vec<String> = targets
        .iter()
        .map(|(name, org, space)| format!("{TARGET} {name} ({org} / {space})"))
        .collect();
    names.extend(labels(orgs, &favorites.orgs, FAVORITE, indent));

    let mut rows: Vec<Row> = targets
        .into_iter()
        .map(|(_, org, space)| Row::Target {
            org: org.clone(),
            space: space.clone(),
        })
        .collect();
    rows.extend(orgs.iter().map(|o| Row::Org(o.guid.clone())));
    (rows, names)
}

/// First picker: saved targets and orgs, with `current` preselected and
/// filtered by `search`. Tab edits the name of the highlighted row and then
/// shows the picker again.
fn pick_first(
    config: &CfConfig,
    all: &mut AllFavorites,
    orgs: &mut [Resource],
    mut current: Row,
    search: &mut String,
) -> Result<Option<First>> {
    loop {
        let favorites = all.entry(config.api.clone()).or_default();
        sort_named(orgs, &favorites.orgs);
        let (mut rows, names) = first_rows(orgs, favorites);
        let default = rows.iter().position(|r| *r == current).unwrap_or(0);
        match pick(
            "Org",
            &names,
            default,
            "[Tab] name selected entry  [Esc] quit",
            search,
        )? {
            Picked::Cancelled => return Ok(None),
            Picked::Item(i) => {
                return Ok(match rows.swap_remove(i) {
                    Row::Target { org, space } => Some(First::Target { org, space }),
                    Row::Org(guid) => orgs
                        .iter()
                        .find(|o| o.guid == guid)
                        .cloned()
                        .map(First::Org),
                })
            }
            Picked::Tab(i) => {
                // Keep the edited row selected when the picker comes back.
                current = rows.swap_remove(i);
                match &current {
                    Row::Target { org, space } => {
                        let saved = favorites.targets.get(org);
                        let old = saved.and_then(|s| s.get(space)).cloned();
                        if let Some(name) = edit_name(&[org, space], &old.unwrap_or_default())? {
                            edit_favorites(all, &config.api, |f| {
                                set_name(f.targets.entry(org.clone()).or_default(), space, name)
                            })?;
                        }
                    }
                    Row::Org(guid) => {
                        let Some(org) = orgs.iter().find(|o| &o.guid == guid) else {
                            continue;
                        };
                        let old = favorites.orgs.get(&org.name).cloned().unwrap_or_default();
                        if let Some(name) = edit_name(&[&org.name], &old)? {
                            edit_favorites(all, &config.api, |f| {
                                set_name(&mut f.orgs, &org.name, name)
                            })?;
                        }
                    }
                }
            }
        }
    }
}

/// Space picker. Tab saves the highlighted space together with `org` as a
/// target under a name of the user's own, and then shows the picker again.
/// `None` if left with Esc.
fn pick_space(
    config: &CfConfig,
    all: &mut AllFavorites,
    org: &str,
    mut spaces: Vec<Resource>,
) -> Result<Option<String>> {
    let mut current = config.space.guid.clone();
    let mut search = String::new();
    loop {
        let saved = all
            .entry(config.api.clone())
            .or_default()
            .targets
            .entry(org.to_string())
            .or_default();
        sort_named(&mut spaces, saved);
        let names = labels(&spaces, saved, TARGET, !saved.is_empty());
        let default = spaces.iter().position(|s| s.guid == current).unwrap_or(0);
        let keys = "[Tab] save selected space as target  [Esc] back";
        match pick("Space", &names, default, keys, &mut search)? {
            Picked::Cancelled => return Ok(None),
            Picked::Item(i) => return Ok(Some(spaces.swap_remove(i).name)),
            Picked::Tab(i) => {
                // Keep the edited space selected when the picker comes back.
                current = spaces[i].guid.clone();
                let space = &spaces[i].name;
                let old = saved.get(space).cloned().unwrap_or_default();
                if let Some(name) = edit_name(&[org, space], &old)? {
                    edit_favorites(all, &config.api, |f| {
                        set_name(f.targets.entry(org.to_string()).or_default(), space, name)
                    })?;
                }
            }
        }
    }
}

fn list_spaces(org_guid: &str, cancel: &AtomicBool) -> Result<Vec<Resource>> {
    let path = format!("/v3/spaces?organization_guids={org_guid}&order_by=name&per_page=5000");
    list_all(&path, cancel)
}

/// The spaces of an org being fetched while the org picker is open.
struct Ahead {
    org_guid: String,
    cancel: Arc<AtomicBool>,
    fetch: JoinHandle<Result<Vec<Resource>>>,
}

/// The spaces of the orgs, by org GUID, as far as they were asked for.
#[derive(Default)]
struct Spaces {
    fetched: HashMap<String, Vec<Resource>>,
    ahead: Option<Ahead>,
}

impl Spaces {
    /// Starts fetching the spaces of an org that is likely to be picked, so
    /// that they are there by the time it is.
    fn fetch_ahead(&mut self, org_guid: &str) {
        let guid = org_guid.to_string();
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        self.ahead = Some(Ahead {
            org_guid: org_guid.to_string(),
            cancel,
            fetch: std::thread::spawn(move || list_spaces(&guid, &flag)),
        });
    }

    /// Ends what `fetch_ahead` started: waits for it if it fetches the
    /// spaces of the org `wanted`, stops it otherwise. Has to be done before
    /// cf is run again: cf writes its config when it ends, and one that
    /// started earlier would put back what the other changed, like the
    /// target.
    fn settle(&mut self, wanted: Option<&str>) {
        if let Some(ahead) = self.ahead.take() {
            if wanted != Some(&ahead.org_guid) {
                ahead.cancel.store(true, Ordering::SeqCst);
            }
            // Not worth an error if it failed: they are fetched again, and
            // that tells why, if the org is picked.
            if let Ok(Ok(spaces)) = ahead.fetch.join() {
                self.fetched.insert(ahead.org_guid, spaces);
            }
        }
    }

    fn of(&mut self, org_guid: &str) -> Result<Vec<Resource>> {
        self.settle(Some(org_guid));
        if let Some(spaces) = self.fetched.get(org_guid) {
            return Ok(spaces.clone());
        }
        let spaces = list_spaces(org_guid, &NOT_CANCELLED)?;
        self.fetched.insert(org_guid.to_string(), spaces.clone());
        Ok(spaces)
    }
}

/// However `run` ends (Esc, an error), a fetch still going on is stopped:
/// its cf would otherwise outlive cf-ts and could write back an old target
/// over one set by hand right after.
impl Drop for Spaces {
    fn drop(&mut self) {
        if self.ahead.is_some() {
            // Not with a picker on the screen that no longer takes keys.
            close_picker();
            self.settle(None);
        }
    }
}

fn target(spaces: &mut Spaces, org: &str, space: Option<&str>) -> Result<i32> {
    finish_picker()?;
    spaces.settle(None);
    let mut args = vec!["target", "-o", org];
    if let Some(space) = space {
        args.extend(["-s", space]);
    }
    let status = Command::new("cf")
        .args(&args)
        .status()
        .context("failed to start cf – is the cf CLI on your PATH?")?;
    Ok(status.code().unwrap_or(1))
}

fn run(password: bool) -> Result<i32> {
    const ORGS: &str = "/v3/organizations?order_by=name&per_page=5000";

    check_terminal()?;
    let mut config = read_config();
    let mut all = load_favorites();

    let mut orgs = match list_all(ORGS, &NOT_CANCELLED) {
        // Without a session, log in right here instead of sending the user
        // off to do it, unless there is nobody to answer cf's questions.
        Err(e) if std::io::stdin().is_terminal() => {
            let reason = e.downcast::<NeedsLogin>()?;
            login(&config, all.get(&config.api), &reason, password)?;
            // `cf login` can change the target. `cf auth` clears it: keep
            // the one from before, so that the picker still starts on it.
            let fresh = read_config();
            if fresh.org.guid.is_empty() {
                config.api = fresh.api;
            } else {
                config = fresh;
            }
            list_all(ORGS, &NOT_CANCELLED)?
        }
        orgs => orgs?,
    };
    if orgs.is_empty() {
        bail!("no orgs found");
    }
    // Preselect the current target if it is a saved one, otherwise its org.
    let saved = all.get(&config.api).is_some_and(|f| {
        f.targets
            .get(&config.org.name)
            .is_some_and(|spaces| spaces.contains_key(&config.space.name))
    });
    let mut current = match saved {
        true => Row::Target {
            org: config.org.name.clone(),
            space: config.space.name.clone(),
        },
        false => Row::Org(config.org.guid.clone()),
    };

    // What was typed in the org picker, so it is still there after coming
    // back from the spaces.
    let mut search = String::new();

    // The org picker starts on the current org, and staying in it to switch
    // the space is common: fetch its spaces while the picker is open.
    let mut spaces = Spaces::default();
    if orgs.iter().any(|o| o.guid == config.org.guid) {
        spaces.fetch_ahead(&config.org.guid);
    }
    loop {
        let org = match pick_first(&config, &mut all, &mut orgs, current, &mut search)? {
            None => return Ok(1), // cancelled with Esc
            Some(First::Target { org, space }) => return target(&mut spaces, &org, Some(&space)),
            Some(First::Org(org)) => org,
        };

        let in_org = spaces.of(&org.guid)?;
        if in_org.is_empty() {
            finish_picker()?;
            eprintln!("Org has no spaces, targeting the org only.");
            return target(&mut spaces, &org.name, None);
        }

        // A single space gets the picker too: Tab there is the only way to
        // save it as a target.
        match pick_space(&config, &mut all, &org.name, in_org)? {
            Some(space) => return target(&mut spaces, &org.name, Some(&space)),
            // Esc: back to the org picker, with this org selected.
            None => {
                // Forget the "Org: NAME" line the org picker left behind.
                PICKED.lock().unwrap().pop();
                current = Row::Org(org.guid);
            }
        }
    }
}

const REPO: &str = "DaBorsten/cf-target-switcher";

/// The numbers of a version like `0.2.1`, or of its tag, `v0.2.1`.
fn parse_version(version: &str) -> Option<Vec<u64>> {
    version
        .strip_prefix('v')
        .unwrap_or(version)
        .split('.')
        .map(|n| n.parse().ok())
        .collect()
}

/// Tag of the latest release, like `v0.2.1`.
fn latest_tag() -> Result<String> {
    // GitHub redirects from here to the release's own page, which, unlike
    // its API, has no rate limit. curl is what the installer needs anyway.
    let out = Command::new("curl")
        .args([
            "--proto",
            "=https",
            "--tlsv1.2",
            "--connect-timeout",
            "15",
            "--max-time",
            "60",
            "-fsSLI",
            "-w",
            "%{url_effective}",
            "-o",
        ])
        .arg(if cfg!(windows) { "NUL" } else { "/dev/null" })
        .arg(format!("https://github.com/{REPO}/releases/latest"))
        .output()
        .context("failed to start curl – is it on your PATH?")?;
    if !out.status.success() {
        bail!(
            "could not look up the latest release:\n{}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let url = String::from_utf8_lossy(&out.stdout);
    match url.trim().rsplit_once("/releases/tag/") {
        Some((_, tag)) => Ok(tag.to_string()),
        None => bail!("no release found at {}", url.trim()),
    }
}

/// The command that installs the release `tag` into `dir`. The install script
/// is the one cf-ts was built with: nothing of the release is run before that
/// script has verified it.
fn installer(tag: &str, dir: &Path) -> Command {
    #[cfg(not(windows))]
    let mut cmd = {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", include_str!("../install.sh")]);
        cmd
    };
    #[cfg(windows)]
    let mut cmd = {
        let mut cmd = Command::new("powershell");
        cmd.args(["-NoProfile", "-Command", "iex $env:CF_TS_INSTALL_SCRIPT"])
            .env("CF_TS_INSTALL_SCRIPT", include_str!("../install.ps1"))
            // Started from PowerShell 7, it would inherit that one's modules
            // and not find its own, like the one with `Get-FileHash`.
            .env_remove("PSModulePath");
        cmd
    };
    cmd.env("CF_TS_VERSION", tag)
        .env("CF_TS_INSTALL_DIR", dir)
        .env("CF_TS_NO_MODIFY_PATH", "1");
    cmd
}

/// Where the install script moves the running cf-ts out of the way on
/// Windows.
fn old_exe() -> Option<PathBuf> {
    Some(std::env::current_exe().ok()?.with_extension("exe.old"))
}

/// Installs the latest release over this cf-ts, if it is a newer one.
fn update() -> Result<i32> {
    let current = env!("CARGO_PKG_VERSION");
    let tag = latest_tag()?;
    // Also makes sure the tag is nothing but a version before it is used.
    let latest = parse_version(&tag).with_context(|| format!("unexpected release tag {tag}"))?;
    if Some(&latest) <= parse_version(current).as_ref() {
        println!("cf-ts {current} is up to date.");
        return Ok(0);
    }
    println!(
        "Updating cf-ts {current} to {}…",
        tag.trim_start_matches('v')
    );

    let exe = std::env::current_exe().context("cannot find the cf-ts executable")?;
    let dir = exe.parent().context("cannot find the cf-ts directory")?;
    // Replacing this one, and keeping it if anything fails, is up to the
    // install script.
    let status = installer(&tag, dir)
        .status()
        .context("failed to start the installer")?;
    if !status.success() {
        bail!("update failed");
    }
    Ok(0)
}

fn main() {
    let mut password = false;
    let mut updating = false;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "update" => updating = true,
            "-h" | "--help" => return println!("{USAGE}"),
            "-V" | "--version" => return println!("cf-ts {}", env!("CARGO_PKG_VERSION")),
            "-p" | "--password" => password = true,
            _ => {
                eprintln!("error: unexpected argument '{arg}'\n\n{USAGE}");
                exit(2);
            }
        }
    }

    if updating && password {
        eprintln!("error: '--password' cannot be used with 'update'\n\n{USAGE}");
        exit(2);
    }

    // The picker and the name input hide the cursor while they are open,
    // and a password prompt turns off the echo; Ctrl+C would exit before
    // either is undone, leaving the terminal without a cursor or echo. The
    // same goes for being told to end (SIGTERM, a closed terminal) and for
    // a panic, whose message would also be lost on the alternate screen.
    save_terminal();
    let _ = ctrlc::set_handler(|| {
        quit();
    });
    let panic_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        close_picker();
        restore_terminal();
        panic_hook(info);
    }));

    // Left behind by an update on Windows, while the old cf-ts still ran.
    if cfg!(windows) {
        let _ = old_exe().map(std::fs::remove_file);
    }

    let result = match updating {
        true => update(),
        false => run(password),
    };
    // Still open after Esc or an error.
    close_picker();
    match result {
        Ok(code) => exit(code),
        Err(e) => {
            eprintln!("error: {e:#}");
            exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resource(name: &str) -> Resource {
        Resource {
            guid: format!("guid-{name}"),
            name: name.to_string(),
        }
    }

    fn names(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(key, name)| (key.to_string(), name.to_string()))
            .collect()
    }

    fn order(items: &[Resource]) -> Vec<&str> {
        items.iter().map(|r| r.name.as_str()).collect()
    }

    #[test]
    fn sort_named_puts_named_items_first() {
        let mut items = vec![resource("b-org"), resource("a-org"), resource("c-org")];
        sort_named(&mut items, &names(&[("c-org", "Zeta"), ("b-org", "alpha")]));
        // Named ones by their own name, whatever its case, then the rest.
        assert_eq!(order(&items), ["b-org", "c-org", "a-org"]);
    }

    #[test]
    fn sort_named_without_names_sorts_by_name() {
        let mut items = vec![resource("b"), resource("C"), resource("a")];
        sort_named(&mut items, &BTreeMap::new());
        assert_eq!(order(&items), ["a", "b", "C"]);
    }

    #[test]
    fn labels_mark_named_items() {
        let items = [resource("org-1"), resource("org-2")];
        let named = names(&[("org-1", "Mine")]);
        assert_eq!(
            labels(&items, &named, FAVORITE, true),
            ["★ Mine (org-1)", "  org-2"]
        );
        assert_eq!(
            labels(&items, &named, TARGET, false),
            ["◆ Mine (org-1)", "org-2"]
        );
    }

    #[test]
    fn group_orders_targets_favorites_rest() {
        assert_eq!(group("◆ Dev (org / dev)"), 0);
        assert_eq!(group("★ Mine (org)"), 1);
        assert_eq!(group("  org"), 2);
        assert_eq!(group("org"), 2);
        assert_eq!(group(""), 2);
    }

    #[test]
    fn hint_start_finds_the_item() {
        assert_eq!(hint_start("★ Mine (org)"), Some(7));
        assert_eq!(hint_start("◆ Dev (org / dev)"), Some(6));
        // Parentheses in the user's name or in the item.
        assert_eq!(hint_start("★ Mine (old) (org)"), Some(13));
        assert_eq!(hint_start("★ Mine (org (eu))"), Some(7));
        // Counted in chars, not bytes.
        assert_eq!(hint_start("★ Büro (org)"), Some(7));
        assert_eq!(hint_start("  org"), None);
        assert_eq!(hint_start("★ Mine (org) eu)"), None);
    }

    #[test]
    fn format_item_keeps_the_text() {
        console::set_colors_enabled_stderr(false);
        let theme = ColorfulTheme::default();
        let matcher = SkimMatcherV2::default();
        for text in ["★ Mine (org (eu))", "◆ Dev (org / dev)", "  org"] {
            let line = format_item(&theme, &matcher, text, true, "org");
            assert!(console::strip_ansi_codes(&line).ends_with(text));
        }
    }

    #[test]
    fn format_hint_turns_brackets_into_key_caps() {
        console::set_colors_enabled_stderr(false);
        let hint = format_hint(&ColorfulTheme::default(), "[Tab] name  [Esc] quit");
        assert_eq!(console::strip_ansi_codes(&hint), " Tab  name   Esc  quit");
    }

    #[test]
    fn set_name_inserts_and_removes() {
        let mut map = BTreeMap::new();
        set_name(&mut map, "org", "Mine".to_string());
        assert_eq!(map, names(&[("org", "Mine")]));
        set_name(&mut map, "org", "Other".to_string());
        assert_eq!(map, names(&[("org", "Other")]));
        set_name(&mut map, "org", String::new());
        assert!(map.is_empty());
    }

    #[test]
    fn first_rows_lists_targets_above_orgs() {
        let orgs = [resource("fav-org"), resource("plain-org")];
        let favorites = Favorites {
            orgs: names(&[("fav-org", "Fav")]),
            targets: BTreeMap::from([
                (
                    "plain-org".to_string(),
                    names(&[("dev", "zulu"), ("prod", "Alpha")]),
                ),
                // Not among the orgs, so it is left out.
                ("gone-org".to_string(), names(&[("dev", "Gone")])),
            ]),
        };
        let (rows, labels) = first_rows(&orgs, &favorites);
        assert_eq!(
            labels,
            [
                "◆ Alpha (plain-org / prod)",
                "◆ zulu (plain-org / dev)",
                "★ Fav (fav-org)",
                "  plain-org",
            ]
        );
        let target = |space: &str| Row::Target {
            org: "plain-org".to_string(),
            space: space.to_string(),
        };
        assert!(rows[0] == target("prod"));
        assert!(rows[1] == target("dev"));
        assert!(rows[2] == Row::Org("guid-fav-org".to_string()));
        assert!(rows[3] == Row::Org("guid-plain-org".to_string()));
    }

    #[test]
    fn first_rows_without_favorites_has_no_indent() {
        let orgs = [resource("a"), resource("b")];
        let (rows, labels) = first_rows(&orgs, &Favorites::default());
        assert_eq!(labels, ["a", "b"]);
        assert_eq!(rows.len(), 2);
    }

    #[test]
    fn favorites_file_format() {
        let json = r#"{
  "https://api.example.com": {
    "orgs": {
      "org-1": "Mine"
    }
  }
}"#;
        let all: AllFavorites = serde_json::from_str(json).unwrap();
        let favorites = &all["https://api.example.com"];
        assert_eq!(favorites.orgs, names(&[("org-1", "Mine")]));
        assert!(favorites.targets.is_empty());
        // Empty maps are left out, so the file reads back as it was written.
        assert_eq!(serde_json::to_string_pretty(&all).unwrap(), json);
    }

    #[test]
    fn parse_version_compares_by_number() {
        assert_eq!(parse_version("v0.2.1"), Some(vec![0, 2, 1]));
        assert_eq!(parse_version("0.2.1"), parse_version("v0.2.1"));
        assert!(parse_version("v0.10.0") > parse_version("v0.9.3"));
        assert!(parse_version("v1.0.0") > parse_version("v0.10.0"));
        assert_eq!(parse_version("v1.0.0-rc1"), None);
        assert_eq!(parse_version("latest; rm -rf ~"), None);
    }

    #[test]
    fn login_failure_keeps_only_the_reason() {
        let msg = "Authenticating...\n\nTemporary Authentication Code ( Get one at https://x/passcode ): \nTemporary Authentication Code ( Get one at https://x/passcode ): API endpoint:   https://api\nAPI version:    3.229.0\nNot logged in. Use 'cf login' or 'cf login --sso' to log in.\nFAILED\nInvalid passcode\nUnable to authenticate.";
        assert_eq!(
            login_failure(msg),
            "Invalid passcode\nUnable to authenticate."
        );
        assert_eq!(login_failure("FAILED"), "FAILED");
    }

    #[test]
    fn login_hint_recognizes_auth_failures() {
        let reason = |msg: &str| login_hint(msg);
        assert_eq!(
            reason("No API endpoint set. Use 'cf login'"),
            Some("No Cloud Foundry API endpoint set.")
        );
        assert_eq!(
            reason("Not logged in. Use 'cf login'"),
            Some("Not logged in to Cloud Foundry.")
        );
        assert_eq!(
            reason(r#"{"errors":[{"title":"CF-InvalidAuthToken","detail":"Invalid Auth Token"}]}"#),
            Some("Your Cloud Foundry session has expired.")
        );
        assert_eq!(
            reason(
                r#"[{"code":10002,"detail":"Authentication error","title":"CF-NotAuthenticated"}]"#
            ),
            Some("Your Cloud Foundry session has expired.")
        );
        assert_eq!(login_hint("Organization not found"), None);
    }

    #[test]
    fn cf_error_tells_login_from_other_failures() {
        let err = cf_error("Not logged in. Use 'cf login'", || "other".to_string());
        let needs_login = err.downcast_ref::<NeedsLogin>().expect("a NeedsLogin");
        assert_eq!(needs_login.0, "Not logged in to Cloud Foundry.");

        let err = cf_error("Organization not found", || "cf failed".to_string());
        assert!(err.downcast_ref::<NeedsLogin>().is_none());
        assert_eq!(err.to_string(), "cf failed");
    }

    #[test]
    fn combined_output_drops_the_bare_failed_line() {
        let output = |stdout: &str, stderr: &str| std::process::Output {
            status: Default::default(),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        };
        assert_eq!(
            combined_output(&output("  body\n", "\nwarning  ")),
            "body\nwarning"
        );
        assert_eq!(combined_output(&output("FAILED\n", "reason")), "reason");
        assert_eq!(combined_output(&output("", "")), "");
    }

    #[test]
    fn ctrl_is_ctrl_alone() {
        let key = |modifiers| KeyEvent::new(KeyCode::Char('c'), modifiers);
        assert!(ctrl(&key(KeyModifiers::CONTROL)));
        assert!(ctrl(&key(KeyModifiers::CONTROL | KeyModifiers::SHIFT)));
        // AltGr on Windows.
        assert!(!ctrl(&key(KeyModifiers::CONTROL | KeyModifiers::ALT)));
        assert!(!ctrl(&key(KeyModifiers::NONE)));
    }

    #[test]
    fn cf_config_reads_the_fields_of_config_json() {
        let json = r#"{
            "ConfigVersion": 3,
            "Target": "https://api.example.com",
            "AuthorizationEndpoint": "https://login.example.com",
            "AccessToken": "bearer secret",
            "OrganizationFields": {"GUID": "org-guid", "Name": "org"},
            "SpaceFields": {"GUID": "space-guid", "Name": "dev", "AllowSSH": true}
        }"#;
        let config: CfConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.api, "https://api.example.com");
        assert_eq!(config.login, "https://login.example.com");
        assert_eq!(
            (config.org.guid.as_str(), config.org.name.as_str()),
            ("org-guid", "org")
        );
        assert_eq!(config.space.name, "dev");

        // Without a target, as after `cf api` alone.
        let config: CfConfig = serde_json::from_str("{}").unwrap();
        assert!(config.api.is_empty() && config.org.name.is_empty());
    }

    fn config_with(org: &str, space: &str) -> CfConfig {
        CfConfig {
            org: Target {
                name: org.to_string(),
                ..Default::default()
            },
            space: Target {
                name: space.to_string(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn known_target_prefers_the_current_one() {
        let favorites = Favorites {
            orgs: names(&[("fav-org", "Fav")]),
            targets: BTreeMap::from([("saved-org".to_string(), names(&[("prod", "P")]))]),
        };
        let config = config_with("org", "dev");
        assert_eq!(
            known_target(&config, Some(&favorites)),
            Some(("org", Some("dev")))
        );
        let config = config_with("org", "");
        assert_eq!(known_target(&config, Some(&favorites)), Some(("org", None)));
    }

    #[test]
    fn known_target_falls_back_to_favorites() {
        let config = CfConfig::default();
        let mut favorites = Favorites {
            orgs: names(&[("fav-org", "Fav")]),
            targets: BTreeMap::from([("saved-org".to_string(), names(&[("prod", "P")]))]),
        };
        assert_eq!(
            known_target(&config, Some(&favorites)),
            Some(("saved-org", Some("prod")))
        );
        // An org left without spaces is no target.
        favorites
            .targets
            .insert("saved-org".to_string(), BTreeMap::new());
        assert_eq!(
            known_target(&config, Some(&favorites)),
            Some(("fav-org", None))
        );
        assert_eq!(known_target(&config, Some(&Favorites::default())), None);
        assert_eq!(known_target(&config, None), None);
    }

    /// Points `CF_HOME` at an empty directory of its own for as long as it
    /// lives. Tests that use it run one at a time, as they share the
    /// environment.
    struct TempCfHome {
        dir: PathBuf,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl TempCfHome {
        fn new(name: &str) -> Self {
            static LOCK: Mutex<()> = Mutex::new(());
            let lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let dir =
                std::env::temp_dir().join(format!("cf-ts-test-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::env::set_var("CF_HOME", &dir);
            TempCfHome { dir, _lock: lock }
        }

        fn file(&self, name: &str) -> PathBuf {
            self.dir.join(".cf").join(name)
        }
    }

    impl Drop for TempCfHome {
        fn drop(&mut self) {
            std::env::remove_var("CF_HOME");
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn cf_home_prefers_cf_home() {
        let home = TempCfHome::new("cf-home");
        assert_eq!(cf_home(), Some(home.dir.clone()));
        assert_eq!(favorites_path(), Some(home.file("cf-ts.json")));
        // Set but empty is the same as not set.
        std::env::set_var("CF_HOME", "");
        assert_ne!(cf_home(), Some(PathBuf::new()));
    }

    #[test]
    fn favorites_round_trip_through_the_file() {
        let home = TempCfHome::new("round-trip");
        assert!(read_favorites().unwrap().is_empty());

        let mut all = AllFavorites::new();
        let favorites = all.entry("https://api".to_string()).or_default();
        favorites.orgs = names(&[("org", "Mine")]);
        favorites
            .targets
            .insert("org".to_string(), names(&[("dev", "Dev")]));
        // Emptied by removing the last name: not to be written.
        favorites
            .targets
            .insert("old-org".to_string(), BTreeMap::new());
        all.insert("https://other".to_string(), Favorites::default());
        save_favorites(&mut all).unwrap();

        let read = read_favorites().unwrap();
        assert_eq!(read.keys().collect::<Vec<_>>(), ["https://api"]);
        assert_eq!(read["https://api"].orgs, names(&[("org", "Mine")]));
        assert_eq!(
            read["https://api"].targets.keys().collect::<Vec<_>>(),
            ["org"]
        );
        // Written in full, and nothing left next to it.
        assert!(std::fs::read_to_string(home.file("cf-ts.json"))
            .unwrap()
            .ends_with("}\n"));
        let files = std::fs::read_dir(home.file("")).unwrap();
        assert_eq!(files.count(), 1);
    }

    #[test]
    fn load_favorites_moves_an_invalid_file_aside() {
        let home = TempCfHome::new("invalid");
        std::fs::create_dir_all(home.file("")).unwrap();
        std::fs::write(home.file("cf-ts.json"), "{ not json").unwrap();

        assert!(load_favorites().is_empty());
        assert!(!home.file("cf-ts.json").exists());
        assert_eq!(
            std::fs::read_to_string(home.file("cf-ts.json.bak")).unwrap(),
            "{ not json"
        );
    }

    #[test]
    fn edit_favorites_keeps_what_was_saved_in_between() {
        let _home = TempCfHome::new("edit");
        let mut all = load_favorites();

        // Saved by another cf-ts after this one read the file.
        let mut other = AllFavorites::new();
        other.entry("https://api".to_string()).or_default().orgs = names(&[("org-a", "A")]);
        save_favorites(&mut other).unwrap();

        edit_favorites(&mut all, "https://api", |f| {
            set_name(&mut f.orgs, "org-b", "B".to_string())
        })
        .unwrap();
        let expected = names(&[("org-a", "A"), ("org-b", "B")]);
        assert_eq!(all["https://api"].orgs, expected);
        assert_eq!(read_favorites().unwrap()["https://api"].orgs, expected);
    }

    fn ahead(
        org_guid: &str,
        fetch: impl FnOnce() -> Result<Vec<Resource>> + Send + 'static,
    ) -> Ahead {
        Ahead {
            org_guid: org_guid.to_string(),
            cancel: Arc::default(),
            fetch: std::thread::spawn(fetch),
        }
    }

    #[test]
    fn spaces_keep_what_was_fetched_ahead() {
        let mut spaces = Spaces::default();
        spaces.ahead = Some(ahead("org-guid", || Ok(vec![resource("dev")])));
        // Taken from the fetch, without asking cf.
        assert_eq!(order(&spaces.of("org-guid").unwrap()), ["dev"]);
        assert!(spaces.ahead.is_none());

        // A failed fetch is not kept, so that the org is asked for again.
        spaces.ahead = Some(ahead("other-guid", || bail!("cf curl failed")));
        spaces.settle(Some("other-guid"));
        assert!(!spaces.fetched.contains_key("other-guid"));
    }

    #[test]
    fn spaces_wait_for_the_fetch_when_dropped() {
        let done = std::sync::Arc::new(AtomicBool::new(false));
        let mut spaces = Spaces::default();
        let flag = done.clone();
        spaces.ahead = Some(ahead("org-guid", move || {
            std::thread::sleep(Duration::from_millis(100));
            flag.store(true, Ordering::SeqCst);
            Ok(Vec::new())
        }));
        drop(spaces);
        assert!(done.load(Ordering::SeqCst));
    }

    #[test]
    fn edit_favorites_loses_nothing_to_edits_at_the_same_time() {
        let _home = TempCfHome::new("parallel");
        std::thread::scope(|scope| {
            for thread in 0..8 {
                scope.spawn(move || {
                    let mut all = AllFavorites::new();
                    for n in 0..10 {
                        edit_favorites(&mut all, "https://api", |f| {
                            set_name(&mut f.orgs, &format!("org-{thread}-{n}"), "x".to_string())
                        })
                        .unwrap();
                    }
                });
            }
        });
        assert_eq!(read_favorites().unwrap()["https://api"].orgs.len(), 80);
    }

    #[test]
    fn edit_favorites_does_not_overwrite_an_invalid_file() {
        let home = TempCfHome::new("edit-invalid");
        let mut all = load_favorites();
        std::fs::create_dir_all(home.file("")).unwrap();
        std::fs::write(home.file("cf-ts.json"), "{ not json").unwrap();
        assert!(edit_favorites(&mut all, "https://api", |_| ()).is_err());
        let text = std::fs::read_to_string(home.file("cf-ts.json")).unwrap();
        assert_eq!(text, "{ not json");
    }

    #[cfg(unix)]
    #[test]
    fn save_favorites_does_not_write_through_a_symlink() {
        let home = TempCfHome::new("symlink");
        std::fs::create_dir_all(home.file("")).unwrap();
        let victim = home.dir.join("victim");
        std::fs::write(&victim, "precious").unwrap();
        let pid = std::process::id();
        for name in [
            "cf-ts.json.tmp".to_string(),
            format!("cf-ts.json.{pid}.tmp"),
        ] {
            std::os::unix::fs::symlink(&victim, home.file(&name)).unwrap();
        }
        let mut all = AllFavorites::new();
        all.entry("https://api".to_string()).or_default().orgs = names(&[("org", "Mine")]);
        save_favorites(&mut all).unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "precious");
        assert!(read_favorites().unwrap().contains_key("https://api"));
    }

    /// Compiles `tests/fake-cf/cf.rs` and puts it on the PATH as `cf`, so
    /// that the tests never run the real one. Call it with a `TempCfHome`.
    fn fake_cf() -> &'static Path {
        static FAKE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        FAKE.get_or_init(|| {
            let dir = std::env::current_exe().unwrap().with_extension("fake-cf");
            std::fs::create_dir_all(&dir).unwrap();
            let cf = dir.join(format!("cf{}", std::env::consts::EXE_SUFFIX));
            // Already there in the process that `quit_stops_cf` starts.
            if std::env::var_os("CF_TS_TEST_QUIT").is_none() {
                let rustc = std::env::var_os("RUSTC").unwrap_or("rustc".into());
                let source = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake-cf/cf.rs");
                let mut cmd = Command::new(rustc);
                cmd.args(["--edition=2021", source, "-o"]).arg(&cf);
                assert!(cmd.status().unwrap().success());
            }
            let path = std::env::var_os("PATH").unwrap_or_default();
            let dirs = std::iter::once(dir).chain(std::env::split_paths(&path));
            std::env::set_var("PATH", std::env::join_paths(dirs).unwrap());
            cf
        })
    }

    /// Starts fetching from the fake cf's slow org and waits until it runs.
    fn fetch_slow_org(home: &TempCfHome) -> Spaces {
        let mut spaces = Spaces::default();
        spaces.fetch_ahead("slow-org");
        let start = Instant::now();
        while !home.dir.join("started").exists() {
            assert!(start.elapsed() < Duration::from_secs(30));
            std::thread::sleep(Duration::from_millis(10));
        }
        spaces
    }

    /// Whether the slow cf got to write its config, once it had the time to.
    fn slow_org_wrote_config(home: &TempCfHome) -> bool {
        std::thread::sleep(Duration::from_millis(2500));
        home.dir.join("config-written").exists()
    }

    #[test]
    fn list_all_follows_pages_but_not_in_circles() {
        let _home = TempCfHome::new("pages");
        fake_cf();
        let items = list_all("/v3/page-1", &NOT_CANCELLED).unwrap();
        assert_eq!(order(&items), ["a", "b"]);
        let error = list_all("/v3/cycle-1", &NOT_CANCELLED).err().unwrap();
        assert!(error.to_string().contains("/v3/cycle-1 twice"), "{error}");
    }

    #[test]
    fn capture_gives_up_after_the_timeout() {
        let _home = TempCfHome::new("timeout");
        fake_cf();
        let start = Instant::now();
        let error = capture(
            Command::new("cf").args(["curl", "/v3/hang"]),
            "",
            &NOT_CANCELLED,
            Duration::from_millis(200),
        )
        .unwrap_err();
        assert!(error.to_string().contains("did not finish"), "{error}");
        assert!(start.elapsed() < Duration::from_secs(30));
    }

    #[test]
    fn failed_cf_login_shows_when_the_orgs_are_fetched() {
        let _home = TempCfHome::new("login");
        fake_cf();
        // cf can fail over the org or space although the login worked.
        cf_login(true, None).unwrap();
        assert!(list_all("/v3/page-1", &NOT_CANCELLED).is_ok());
        // If it did not work, that is an error all the same.
        let error = list_all("/v3/logged-out", &NOT_CANCELLED).err().unwrap();
        assert!(error.is::<NeedsLogin>());
    }

    #[test]
    fn another_org_stops_the_fetch_ahead() {
        let home = TempCfHome::new("other-org");
        fake_cf();
        let mut spaces = fetch_slow_org(&home);
        assert_eq!(order(&spaces.of("other-org").unwrap()), ["dev"]);
        assert!(!spaces.fetched.contains_key("slow-org"));
        assert!(!slow_org_wrote_config(&home));
    }

    #[test]
    fn the_same_org_waits_for_the_fetch_ahead() {
        let home = TempCfHome::new("same-org");
        fake_cf();
        let mut spaces = fetch_slow_org(&home);
        assert_eq!(order(&spaces.of("slow-org").unwrap()), ["slow"]);
    }

    /// `quit` ends the process, so this runs itself again in one of its own.
    #[test]
    fn quit_stops_cf() {
        const NAME: &str = "tests::quit_stops_cf";
        let home = TempCfHome::new("quit");
        fake_cf();
        if std::env::var_os("CF_TS_TEST_QUIT").is_some() {
            let _spaces = fetch_slow_org(&home);
            quit();
        }
        drop(home); // not needed here, other tests can go on meanwhile
        let mut quitting = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME])
            .env("CF_TS_TEST_QUIT", "1")
            .spawn()
            .unwrap();
        // The directory the other process made, which it leaves behind.
        let dir = std::env::temp_dir().join(format!("cf-ts-test-{}-quit", quitting.id()));
        assert_eq!(quitting.wait().unwrap().code(), Some(130));
        assert!(dir.join("started").exists());
        std::thread::sleep(Duration::from_millis(2500));
        let written = dir.join("config-written").exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!written);
    }

    /// Runs the install script over a `cf-ts` that is running, with the
    /// downloads replaced by a release made here. `setup` is run before it
    /// and can break things. Returns whether it succeeded and the files in
    /// the install directory afterwards.
    #[cfg(windows)]
    fn install(name: &str, binary: &[u8], setup: &str) -> (bool, BTreeMap<String, Vec<u8>>) {
        const MOCK: &str = r#"
            function Invoke-WebRequest($Uri, $OutFile, [switch]$UseBasicParsing, $TimeoutSec) {
                $zip = "$env:FAKE_RELEASE\release.zip"
                if ($Uri -like '*.zip') {
                    $name = [IO.Path]::GetFileNameWithoutExtension($Uri)
                    New-Item -ItemType Directory "$env:FAKE_RELEASE\$name" | Out-Null
                    Copy-Item "$env:FAKE_RELEASE\new" "$env:FAKE_RELEASE\$name\cf-ts.exe"
                    Compress-Archive "$env:FAKE_RELEASE\$name" $zip
                    Copy-Item $zip $OutFile
                    "$((Get-FileHash $zip).Hash)  $name.zip" | Set-Content "$env:FAKE_RELEASE\sums"
                } else { Copy-Item "$env:FAKE_RELEASE\sums" $OutFile }
            }
        "#;
        let home = std::env::temp_dir().join(format!("cf-ts-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let dir = home.join("bin [1]");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(home.join("new"), binary).unwrap();
        let exe = dir.join("cf-ts.exe");
        std::fs::copy(fake_cf(), &exe).unwrap();
        let mut running = Command::new(&exe)
            .args(["curl", "/v3/hang"])
            .spawn()
            .unwrap();

        let script = format!("{MOCK}\n{setup}\n{}", include_str!("../install.ps1"));
        let out = installer("v9.9.9", &dir)
            .env("CF_TS_INSTALL_SCRIPT", script)
            .env("CF_TS_SKIP_ATTESTATION", "1")
            .env("FAKE_RELEASE", &home)
            .output()
            .unwrap();
        println!("{name}: {}", combined_output(&out));
        let files = std::fs::read_dir(&dir).unwrap().map(|file| {
            let file = file.unwrap();
            let name = file.file_name().into_string().unwrap();
            (name, std::fs::read(file.path()).unwrap())
        });
        let files = files.collect();
        running.kill().unwrap();
        running.wait().unwrap();
        let _ = std::fs::remove_dir_all(&home);
        (out.status.success(), files)
    }

    #[cfg(windows)]
    #[test]
    fn install_script_replaces_cf_ts_or_leaves_it_alone() {
        let home = TempCfHome::new("install");
        let old = std::fs::read(fake_cf()).unwrap();
        drop(home); // not needed here, other tests can go on meanwhile
                    // Still runs with something behind its end, but is another file.
        let new = [&old[..], b"new"].concat();
        let only_old = BTreeMap::from([("cf-ts.exe".to_string(), old.clone())]);
        // What a disk error between the two renames would do.
        let fail_to_move_in = r#"function Move-Item($LiteralPath, $Destination, [switch]$Force) {
            if ($LiteralPath -like '*.new.exe') { throw 'disk error' }
            Microsoft.PowerShell.Management\Move-Item @PSBoundParameters
        }"#;
        std::thread::scope(|scope| {
            let good = scope.spawn(|| install("good", &new, ""));
            let broken = scope.spawn(|| install("broken", &old[..old.len() / 2], ""));
            let moving = scope.spawn(|| install("moving", &new, fail_to_move_in));

            let both = BTreeMap::from([
                ("cf-ts.exe".to_string(), new.clone()),
                ("cf-ts.exe.old".to_string(), old.clone()),
            ]);
            assert!(good.join().unwrap() == (true, both));
            assert!(broken.join().unwrap() == (false, only_old.clone()));
            assert!(moving.join().unwrap() == (false, only_old.clone()));
        });
    }

    /// The same on Unix, with a `curl` that serves a release made here.
    #[cfg(unix)]
    #[test]
    fn install_script_installs_only_what_matches_the_checksum() {
        let home = TempCfHome::new("install");
        let release = r#"#!/bin/sh
for out; do case "$out" in https:*) url=$out ;; esac; done
cd "$CF_HOME"
case "$url" in
*.tar.gz)
	name=$(basename "$url" .tar.gz)
	mkdir -p "$name" && cp new "$name/cf-ts"
	tar -czf "$name.tar.gz" "$name"
	{ sha256sum "$name.tar.gz" 2>/dev/null || shasum -a 256 "$name.tar.gz"; } >sums
	[ -z "$BAD_SUM" ] || echo "0000  $name.tar.gz" >sums
	cp "$name.tar.gz" "$out" ;;
*) cp sums "$out" ;;
esac
"#;
        use std::os::unix::fs::PermissionsExt;
        let curl = home.dir.join("curl");
        std::fs::write(&curl, release).unwrap();
        std::fs::set_permissions(&curl, PermissionsExt::from_mode(0o755)).unwrap();
        std::fs::write(home.dir.join("new"), "#!/bin/sh\necho cf-ts 9.9.9\n").unwrap();
        let bin = home.dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("cf-ts"), "old").unwrap();
        let path = format!(
            "{}:{}",
            home.dir.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let install = |bad_sum: &str| {
            let out = installer("v9.9.9", &bin)
                .env("PATH", &path)
                .env("BAD_SUM", bad_sum)
                .env("CF_TS_SKIP_ATTESTATION", "1")
                .output()
                .unwrap();
            println!("{}", combined_output(&out));
            let installed = std::fs::read_to_string(bin.join("cf-ts")).unwrap();
            (out.status.success(), installed)
        };
        assert_eq!(install("1"), (false, "old".to_string()));
        let (ok, installed) = install("");
        assert!(ok && installed.contains("9.9.9"), "{installed}");
    }
}
