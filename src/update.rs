//! `vocaline update`: moves the installed package to a release of GitHub, forward or back.
//!
//! It goes to the network only when it is run. The release is chosen from GitHub's public
//! API, the package is downloaded into a private folder and checked against the sha256 GitHub
//! publishes, and `sudo pacman -U` installs that very file in the terminal, where pacman asks
//! its own confirmation. The system around it (GitHub, pacman, systemd, the daemon) is behind
//! ports, so the logic is tested with fakes.

use crate::meeting_cli::Systemd;
use crate::setup::{self, Fetch};
use serde::Deserialize;
use std::fmt;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str::FromStr;
use std::time::Duration;

const API: &str = "https://api.github.com/repos/KristenJestin/vocaline";
const DOWNLOAD: &str = "https://github.com/KristenJestin/vocaline/releases/download";

/// The names of the private folders; the process number follows, so the folder of an update
/// that was killed can be told from one that is running.
const FOLDER: &str = "vocaline-update-";

/// How long the daemon is given to answer a question.
const ANSWER_WITHIN: Duration = Duration::from_secs(5);

/// What `vocaline update` was asked to move to.
#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    /// The latest of what is installed: a beta stays on the betas, a stable release on the
    /// stable ones. It never goes back.
    Same,
    /// The latest beta, or the latest stable release when it is above it. Never goes back.
    Beta,
    /// The latest stable release, even when it is older than what is installed.
    Stable,
    /// That release, whatever is installed.
    Version(Version),
}

/// A version of Vocaline, ordered as pacman orders the versions of the package.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version {
    core: (u32, u32, u32),
    kind: Kind,
}

/// In the order of the versions: a beta comes before the release it leads to, and a build of
/// `dev` made after a release (`0.1.2.r4.gbd549b5`) comes after it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Beta(u32),
    Stable,
    Build(u32, String),
}

fn core(text: &str) -> Option<(u32, u32, u32)> {
    let mut numbers = text.split('.').map(|n| n.parse::<u32>().ok());
    let version = (numbers.next()??, numbers.next()??, numbers.next()??);
    numbers.next().is_none().then_some(version)
}

impl FromStr for Version {
    type Err = String;

    /// `0.2.0` or `0.2.0-beta.7`, with or without the `v` of a tag.
    fn from_str(text: &str) -> Result<Version, String> {
        let wrong = || format!("{text:?} is not a version, such as 0.2.0-beta.7 or 0.2.0");
        let plain = text.strip_prefix('v').unwrap_or(text);
        let (numbers, kind) = match plain.split_once("-beta.") {
            Some((numbers, beta)) => (numbers, Kind::Beta(beta.parse().map_err(|_| wrong())?)),
            None => (plain, Kind::Stable),
        };
        Ok(Version {
            core: core(numbers).ok_or_else(wrong)?,
            kind,
        })
    }
}

impl Version {
    /// The version of a tag of the repository (`v0.2.0-beta.7`); anything else is no release
    /// of ours (`dev-latest`, a tag nobody asked for).
    fn of_tag(tag: &str) -> Option<Version> {
        tag.strip_prefix('v')?.parse().ok()
    }

    /// What pacman says: the version of the package and its release (`0.2.0beta7-1`), or a
    /// build of `dev` (`0.1.2.r4.gbd549b5-1`).
    pub fn of_package(text: &str) -> Option<Version> {
        let (version, release) = text.rsplit_once('-')?;
        if release.is_empty() || !release.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        if let Some((numbers, beta)) = version.split_once("beta") {
            return Some(Version {
                core: core(numbers)?,
                kind: Kind::Beta(beta.parse().ok()?),
            });
        }
        if let Some((numbers, rest)) = version.split_once(".r") {
            let (count, hash) = rest.split_once(".g")?;
            return Some(Version {
                core: core(numbers)?,
                kind: Kind::Build(count.parse().ok()?, hash.to_string()),
            });
        }
        Some(Version {
            core: core(version)?,
            kind: Kind::Stable,
        })
    }

    /// The version as the package writes it: `0.2.0beta7` sorts before `0.2.0`.
    fn in_package(&self) -> String {
        let (x, y, z) = self.core;
        match &self.kind {
            Kind::Beta(n) => format!("{x}.{y}.{z}beta{n}"),
            _ => self.to_string(),
        }
    }

    fn tag(&self) -> String {
        format!("v{self}")
    }

    fn asset(&self) -> String {
        format!("vocaline-{}-1-x86_64.pkg.tar.zst", self.in_package())
    }

    fn is_stable(&self) -> bool {
        self.kind == Kind::Stable
    }

    fn name(&self) -> &'static str {
        if self.is_stable() { "stable" } else { "beta" }
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (x, y, z) = self.core;
        match &self.kind {
            Kind::Beta(n) => write!(f, "{x}.{y}.{z}-beta.{n}"),
            Kind::Stable => write!(f, "{x}.{y}.{z}"),
            Kind::Build(count, hash) => write!(f, "{x}.{y}.{z}.r{count}.g{hash}"),
        }
    }
}

/// A release of GitHub, as far as the choice needs it.
#[derive(Debug, Deserialize)]
struct Release {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    assets: Vec<Asset>,
}

#[derive(Debug, Clone, Deserialize)]
struct Asset {
    name: String,
    size: u64,
    /// `sha256:…`, as GitHub computes it when the file is uploaded.
    digest: Option<String>,
}

/// A release of ours that has its package.
#[derive(Debug, Clone)]
struct Candidate {
    version: Version,
    asset: Asset,
}

impl Candidate {
    fn of(release: Release) -> Option<Candidate> {
        if release.draft {
            return None;
        }
        let version = Version::of_tag(&release.tag_name)?;
        let asset = release
            .assets
            .into_iter()
            .find(|asset| asset.name == version.asset())?;
        Some(Candidate { version, asset })
    }

    /// The sha256 GitHub publishes for the package; a package without one is not installed.
    fn sha256(&self) -> Result<&str, String> {
        self.asset
            .digest
            .as_deref()
            .and_then(|digest| digest.strip_prefix("sha256:"))
            .filter(|hex| hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or_else(|| {
                format!(
                    "GitHub publishes no sha256 for {}: it is not installed, since nothing could \
                     check it",
                    self.asset.name
                )
            })
    }
}

/// The releases, read from GitHub's public API with no token.
struct Github<'a> {
    fetch: &'a dyn Fetch,
    /// Where an answer is written to be read: inside the private folder.
    file: PathBuf,
}

impl Github<'_> {
    fn get<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T, String> {
        let url = format!("{API}/{path}");
        self.fetch.fetch(&url, &self.file)?;
        let answer = std::fs::read(&self.file).map_err(|e| format!("{url}: {e}"))?;
        let _ = std::fs::remove_file(&self.file);
        serde_json::from_slice(&answer)
            .map_err(|e| format!("GitHub answered something unexpected for {url}: {e}"))
    }

    /// The newest releases, and the latest stable one on top: the first page may hold nothing
    /// but betas, however many there are.
    fn listing(&self) -> Result<Vec<Candidate>, String> {
        let page: Vec<Release> = self.get("releases?per_page=100")?;
        let mut candidates: Vec<Candidate> = page.into_iter().filter_map(Candidate::of).collect();
        // No stable release yet is an error of GitHub's, not of ours.
        if let Ok(latest) = self.get::<Release>("releases/latest") {
            candidates.extend(Candidate::of(latest));
        }
        Ok(candidates)
    }

    fn tagged(&self, version: &Version) -> Result<Candidate, String> {
        let tag = version.tag();
        let release: Release = self
            .get(&format!("releases/tags/{tag}"))
            .map_err(|e| format!("GitHub has no release {tag}, or could not be reached ({e})"))?;
        Candidate::of(release)
            .filter(|c| c.version == *version)
            .ok_or_else(|| format!("the release {tag} has no package for this machine"))
    }
}

/// What is chosen: install it, or nothing to do and why.
enum Decision {
    Install { older: bool },
    AlreadyThere,
    Newer,
}

fn decide(installed: &Version, request: &Request, target: &Version) -> Decision {
    if target == installed {
        Decision::AlreadyThere
    } else if target < installed && matches!(request, Request::Same | Request::Beta) {
        // Only `--stable` and `--version` go back: the others never take the user off a
        // version that is above the latest.
        Decision::Newer
    } else {
        Decision::Install {
            older: target < installed,
        }
    }
}

fn find(github: &Github, request: &Request, installed: &Version) -> Result<Candidate, String> {
    let stable_only = match request {
        Request::Version(version) => return github.tagged(version),
        Request::Stable => true,
        Request::Same => installed.is_stable(),
        Request::Beta => false,
    };
    github
        .listing()?
        .into_iter()
        .filter(|c| !stable_only || c.version.is_stable())
        .max_by(|a, b| a.version.cmp(&b.version))
        .ok_or_else(|| {
            let what = if stable_only {
                "stable release"
            } else {
                "release"
            };
            format!("GitHub has no {what} of vocaline with a package")
        })
}

/// What stops an update: the daemon is in use.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Busy {
    Meeting,
    Dictation,
}

impl Busy {
    fn refusal(self) -> String {
        let (what, more) = match self {
            Busy::Meeting => (
                "a meeting is going on",
                " (recording, paused or still being written)",
            ),
            Busy::Dictation => ("a dictation is going on", ""),
        };
        format!("{what}{more}: nothing was updated, so as not to cut it; try again once it is over")
    }

    fn what(self) -> &'static str {
        match self {
            Busy::Meeting => "a meeting",
            Busy::Dictation => "a dictation",
        }
    }
}

/// Whether the daemon is recording a meeting or listening.
pub trait Daemon {
    /// None when it is not in use, or when none answers: there is nothing to cut.
    fn busy(&self) -> Result<Option<Busy>, String>;
}

/// The daemon of the control socket.
pub struct Socket(pub PathBuf);

impl Socket {
    /// What the daemon answers to one line; none when no daemon listens.
    fn ask(&self, line: &str) -> Result<Option<serde_json::Value>, String> {
        let Ok(mut stream) = UnixStream::connect(&self.0) else {
            return Ok(None);
        };
        let asked = stream
            .set_read_timeout(Some(ANSWER_WITHIN))
            .and_then(|()| writeln!(stream, "{line}"));
        let mut answer = String::new();
        asked
            .and_then(|()| BufReader::new(stream).read_line(&mut answer))
            .map_err(|e| format!("the daemon on {} does not answer: {e}", self.0.display()))?;
        serde_json::from_str(&answer)
            .map(Some)
            .map_err(|_| format!("unexpected answer from the daemon: {answer:?}"))
    }
}

impl Daemon for Socket {
    fn busy(&self) -> Result<Option<Busy>, String> {
        // A daemon of an older version does not know `meeting status` and answers with an
        // error: that is no meeting.
        match self.ask("meeting status")? {
            None => return Ok(None),
            Some(answer) if answer.get("error").is_none() && !answer["meeting"].is_null() => {
                return Ok(Some(Busy::Meeting));
            }
            Some(_) => {}
        }
        let Some(answer) = self.ask("status")? else {
            return Ok(None);
        };
        match (answer["state"].as_str(), answer["error"].as_str()) {
            (Some("idle"), _) => Ok(None),
            (Some(_), _) => Ok(Some(Busy::Dictation)),
            (None, Some(error)) => Err(error.to_string()),
            (None, None) => Err(format!("unexpected answer from the daemon: {answer}")),
        }
    }
}

/// The package manager.
pub trait Packages {
    /// The version of the package that owns this program (`0.2.0beta7-1`); none when it was
    /// not installed by the package, or when there is no pacman.
    fn installed(&self) -> Option<String>;
    /// Installs a package file, in the terminal: it asks for the password and the confirmation.
    fn install(&self, package: &Path) -> Result<(), String>;
}

pub struct Pacman;

impl Packages for Pacman {
    fn installed(&self) -> Option<String> {
        let output = |args: &[&str], path: Option<&Path>| {
            let mut command = Command::new("pacman");
            command.args(args).args(path);
            let output = command.stderr(std::process::Stdio::null()).output().ok()?;
            output
                .status
                .success()
                .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
        };
        // Whoever owns the program that runs, not just a package of that name: a build made by
        // hand, run while the package is also installed, is not updated by it.
        let exe = std::env::current_exe().ok()?;
        (output(&["-Qoq"], Some(&exe))? == "vocaline").then_some(())?;
        let line = output(&["-Q", "vocaline"], None)?;
        line.split_whitespace().nth(1).map(str::to_string)
    }

    fn install(&self, package: &Path) -> Result<(), String> {
        let status = Command::new("sudo")
            .args(["pacman", "-U"])
            .arg(package)
            .status()
            .map_err(|e| format!("sudo could not be run: {e}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("pacman did not install the package ({status})"))
        }
    }
}

/// The user service of the daemon.
pub trait Unit {
    fn is_active(&self) -> bool;
    fn restart(&self) -> Result<(), String>;
}

impl Unit for Systemd {
    fn is_active(&self) -> bool {
        Command::new("systemctl")
            .args(["--user", "is-active", "--quiet", "vocaline.service"])
            .status()
            .is_ok_and(|status| status.success())
    }

    fn restart(&self) -> Result<(), String> {
        let output = Command::new("systemctl")
            .args(["--user", "restart", "vocaline.service"])
            .output()
            .map_err(|e| format!("systemctl could not be run: {e}"))?;
        if output.status.success() {
            return Ok(());
        }
        Err(format!(
            "vocaline.service could not be restarted: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

/// `vocaline setup` of the version just installed: only it knows which models it needs.
pub trait Setup {
    fn run(&self) -> Result<(), String>;
}

/// The program the package installs, not this process, whose file was replaced.
pub struct Installed;

impl Setup for Installed {
    fn run(&self) -> Result<(), String> {
        let status = Command::new("/usr/bin/vocaline")
            .arg("setup")
            .status()
            .map_err(|e| format!("it could not be run: {e}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(status.to_string())
        }
    }
}

/// `curl` for GitHub's API: quiet, naming no one but the program, and never leaving HTTPS.
pub struct CurlApi;

impl Fetch for CurlApi {
    fn fetch(&self, url: &str, to: &Path) -> Result<(), String> {
        let status = Command::new("curl")
            .args(["--fail", "--silent", "--location"])
            .args(["--proto", "=https", "--proto-redir", "=https"])
            .args(["--user-agent", "vocaline"])
            .args(["--header", "Accept: application/vnd.github+json"])
            .arg("--output")
            .arg(to)
            .arg(url)
            .status()
            .map_err(|e| format!("curl: {e}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("curl could not read {url} ({status})"))
        }
    }
}

/// A folder only its owner can enter, where the package is downloaded, checked and installed
/// from: nobody else can change the file between the two. It is removed with its content when
/// the update ends, whatever way it ends.
struct Private(PathBuf);

impl Private {
    fn create(base: &Path) -> Result<Private, String> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let path = base.join(format!("{FOLDER}{}-{nanos}", std::process::id()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(Private(path))
    }
}

impl Drop for Private {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Removes the folders of updates that were killed (Ctrl-C leaves no time to clean up): ours,
/// real folders, and whose process is gone.
fn clear_stale(base: &Path) {
    let Ok(entries) = std::fs::read_dir(base) else {
        return;
    };
    let me = rustix::process::getuid().as_raw();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let pid = name
            .to_str()
            .and_then(|name| name.strip_prefix(FOLDER))
            .and_then(|rest| rest.split('-').next())
            .and_then(|pid| pid.parse::<u32>().ok());
        let Some(pid) = pid else { continue };
        if Path::new("/proc").join(pid.to_string()).exists() {
            continue;
        }
        let path = entry.path();
        // Not followed: a link of that name is not ours to remove through.
        if path
            .symlink_metadata()
            .is_ok_and(|meta| meta.is_dir() && meta.uid() == me)
        {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

/// Everything `update` reaches outside of itself.
pub struct Ports<'a> {
    /// The releases.
    pub api: &'a dyn Fetch,
    /// The package.
    pub download: &'a dyn Fetch,
    pub packages: &'a dyn Packages,
    pub unit: &'a dyn Unit,
    pub daemon: &'a dyn Daemon,
    pub setup: &'a dyn Setup,
    /// Whether the command runs in a terminal, where `sudo` and `pacman` can ask.
    pub terminal: bool,
    /// Where the private folder is made.
    pub scratch: &'a Path,
}

pub fn update(request: Request, ports: &Ports, out: &mut impl Write) -> Result<(), String> {
    let shown = |e: std::io::Error| e.to_string();
    let installed = ports
        .packages
        .installed()
        .ok_or("this vocaline was not installed by its package (built by hand?): it cannot be updated this way")?;
    let installed = Version::of_package(&installed)
        .ok_or_else(|| format!("cannot tell what version {installed:?} is"))?;
    if let Some(busy) = ports.daemon.busy()? {
        return Err(busy.refusal());
    }

    clear_stale(ports.scratch);
    let folder = Private::create(ports.scratch)?;
    let github = Github {
        fetch: ports.api,
        file: folder.0.join("release.json"),
    };
    let target = find(&github, &request, &installed)?;
    let version = &target.version;
    let older = match decide(&installed, &request, version) {
        Decision::AlreadyThere => {
            return writeln!(out, "nothing to do: {installed} is already installed").map_err(shown);
        }
        Decision::Newer => {
            return writeln!(
                out,
                "nothing to do: {installed} is installed, newer than the latest release, {version}"
            )
            .map_err(shown);
        }
        Decision::Install { older } => older,
    };
    let sha256 = target.sha256()?.to_ascii_lowercase();
    writeln!(out, "installed: {installed}").map_err(shown)?;
    writeln!(
        out,
        "installing: {version} ({}, {}){}",
        version.name(),
        setup::size(target.asset.size),
        if older {
            ", older than what is installed: going back"
        } else {
            ""
        }
    )
    .map_err(shown)?;
    if !ports.terminal {
        return Err(format!(
            "no terminal: sudo and pacman ask their questions in one; run this in a terminal: \
             vocaline update --version {version}"
        ));
    }

    let package = folder.0.join(&target.asset.name);
    let url = format!("{DOWNLOAD}/{}/{}", version.tag(), target.asset.name);
    ports.download.fetch(&url, &package)?;
    let (_, found) = setup::digest(&package)?;
    if found != sha256 {
        return Err(format!(
            "{} does not match the sha256 GitHub publishes (it is {found}): nothing was installed",
            target.asset.name
        ));
    }
    writeln!(out, "checked: the sha256 is the one GitHub publishes").map_err(shown)?;

    // A meeting may have started during the download, which is long.
    if let Some(busy) = ports.daemon.busy()? {
        return Err(busy.refusal());
    }
    let was_running = ports.unit.is_active();
    ports.packages.install(&package)?;
    writeln!(out, "done: vocaline {version} is installed").map_err(shown)?;

    // Before the restart, so the daemon starts with every file it needs. A failure does not
    // undo the update: it is said last, once the service is seen to.
    let set_up = ports.setup.run();
    if was_running {
        // Pacman waited for an answer, perhaps for long.
        match ports.daemon.busy() {
            Ok(None) => {
                ports.unit.restart()?;
                writeln!(out, "vocaline.service started again").map_err(shown)?;
            }
            Ok(Some(busy)) => writeln!(
                out,
                "vocaline.service not started again, so as not to cut {} that began: it still \
                 runs the old version; once it is over: systemctl --user restart vocaline.service",
                busy.what()
            )
            .map_err(shown)?,
            Err(e) => writeln!(
                out,
                "vocaline.service not started again ({e}): it still runs the old version; \
                 systemctl --user restart vocaline.service"
            )
            .map_err(shown)?,
        }
    } else {
        writeln!(out, "vocaline.service was not running: left so").map_err(shown)?;
    }
    set_up.map_err(|e| {
        format!("vocaline {version} is installed, but `vocaline setup` failed ({e}): run it again")
    })
}

#[cfg(test)]
mod tests;
