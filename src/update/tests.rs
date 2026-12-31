use super::*;
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::rc::Rc;
use std::thread;

type Log = Rc<RefCell<Vec<String>>>;

const PACKAGE: &[u8] = b"a package";

fn sha(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn version(text: &str) -> Version {
    text.parse().unwrap()
}

fn scratch(name: &str) -> PathBuf {
    let folder = std::env::temp_dir().join(format!(
        "vocaline-update-test-{}-{name}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    folder
}

/// A release as GitHub's API says it, with the package of that tag.
fn release(tag: &str, digest: Option<&str>) -> serde_json::Value {
    let version = Version::of_tag(tag);
    let name = version.map_or("other.txt".to_string(), |v| v.asset());
    let mut asset = serde_json::json!({ "name": name, "size": 312_400_000 });
    if let Some(digest) = digest {
        asset["digest"] = digest.into();
    }
    serde_json::json!({ "tag_name": tag, "draft": false, "assets": [asset] })
}

fn published(tag: &str) -> serde_json::Value {
    release(tag, Some(&format!("sha256:{}", sha(PACKAGE))))
}

const LISTING: &str = "https://api.github.com/repos/KristenJestin/vocaline/releases?per_page=100";
const LATEST: &str = "https://api.github.com/repos/KristenJestin/vocaline/releases/latest";

fn package_url(tag: &str) -> String {
    let name = Version::of_tag(tag).unwrap().asset();
    format!("https://github.com/KristenJestin/vocaline/releases/download/{tag}/{name}")
}

/// GitHub and the place the package is downloaded from: what each URL answers.
struct FakeNetwork {
    log: Log,
    answers: RefCell<HashMap<String, Result<Vec<u8>, String>>>,
}

impl FakeNetwork {
    fn serve(&self, url: &str, body: impl Into<Vec<u8>>) {
        self.answers
            .borrow_mut()
            .insert(url.to_string(), Ok(body.into()));
    }

    fn fail(&self, url: &str) {
        self.answers
            .borrow_mut()
            .insert(url.to_string(), Err("connection reset".into()));
    }

    fn releases(&self, page: &[serde_json::Value], latest: Option<&str>) {
        self.serve(LISTING, serde_json::to_vec(page).unwrap());
        if let Some(tag) = latest {
            self.serve(LATEST, serde_json::to_vec(&published(tag)).unwrap());
        }
    }
}

impl Fetch for FakeNetwork {
    fn fetch(&self, url: &str, to: &Path) -> Result<(), String> {
        self.log.borrow_mut().push(format!("fetch {url}"));
        match self.answers.borrow().get(url) {
            Some(Ok(body)) => std::fs::write(to, body).map_err(|e| e.to_string()),
            Some(Err(e)) => Err(e.clone()),
            None => Err(format!("404 {url}")),
        }
    }
}

struct FakePackages {
    log: Log,
    installed: Option<&'static str>,
    refuses: bool,
    /// What the file held, and whether its folder was private, when pacman was given it.
    installs: RefCell<Vec<(Vec<u8>, u32)>>,
}

impl Packages for FakePackages {
    fn installed(&self) -> Option<String> {
        self.installed.map(str::to_string)
    }

    fn install(&self, package: &Path) -> Result<(), String> {
        self.log.borrow_mut().push("pacman -U".into());
        let mode = std::fs::metadata(package.parent().unwrap())
            .unwrap()
            .permissions()
            .mode();
        self.installs
            .borrow_mut()
            .push((std::fs::read(package).unwrap(), mode & 0o777));
        if self.refuses {
            Err("pacman did not install the package (exit status: 1)".into())
        } else {
            Ok(())
        }
    }
}

struct FakeUnit {
    log: Log,
    active: bool,
}

impl Unit for FakeUnit {
    fn is_active(&self) -> bool {
        self.active
    }

    fn restart(&self) -> Result<(), String> {
        self.log.borrow_mut().push("restart".into());
        Ok(())
    }
}

/// What the daemon says each time it is asked, the last answer going on for ever.
struct FakeDaemon {
    answers: RefCell<Vec<Result<Option<Busy>, String>>>,
}

impl Daemon for FakeDaemon {
    fn busy(&self) -> Result<Option<Busy>, String> {
        let mut answers = self.answers.borrow_mut();
        if answers.len() > 1 {
            answers.remove(0)
        } else {
            answers[0].clone()
        }
    }
}

struct FakeSetup {
    log: Log,
    fails: bool,
}

impl Setup for FakeSetup {
    fn run(&self) -> Result<(), String> {
        self.log.borrow_mut().push("setup".into());
        if self.fails {
            Err("exit status: 1".into())
        } else {
            Ok(())
        }
    }
}

/// The machine of an update, and what the update did on it.
struct Rig {
    log: Log,
    network: FakeNetwork,
    packages: FakePackages,
    unit: FakeUnit,
    daemon: FakeDaemon,
    setup: FakeSetup,
    terminal: bool,
    scratch: PathBuf,
}

impl Rig {
    /// A machine with `installed` (pacman's word for it), and GitHub holding `page`, the
    /// latest stable release being `latest`.
    fn new(name: &str, installed: &'static str, page: &[&str], latest: &str) -> Rig {
        let log = Log::default();
        let network = FakeNetwork {
            log: log.clone(),
            answers: RefCell::default(),
        };
        let page: Vec<_> = page.iter().map(|tag| published(tag)).collect();
        network.releases(&page, Some(latest));
        for tag in page
            .iter()
            .map(|r| r["tag_name"].as_str().unwrap())
            .chain([latest])
        {
            if Version::of_tag(tag).is_some() {
                network.serve(&package_url(tag), PACKAGE);
            }
        }
        Rig {
            network,
            packages: FakePackages {
                log: log.clone(),
                installed: Some(installed),
                refuses: false,
                installs: RefCell::default(),
            },
            unit: FakeUnit {
                log: log.clone(),
                active: true,
            },
            daemon: FakeDaemon {
                answers: RefCell::new(vec![Ok(None)]),
            },
            setup: FakeSetup {
                log: log.clone(),
                fails: false,
            },
            terminal: true,
            scratch: scratch(name),
            log,
        }
    }

    fn run(&self, request: Request) -> (Result<(), String>, String) {
        let ports = Ports {
            api: &self.network,
            download: &self.network,
            packages: &self.packages,
            unit: &self.unit,
            daemon: &self.daemon,
            setup: &self.setup,
            terminal: self.terminal,
            scratch: &self.scratch,
        };
        let mut out = Vec::new();
        let result = update(request, &ports, &mut out);
        (result, String::from_utf8(out).unwrap())
    }

    /// What was installed, as the version of its tag.
    fn installed_tag(&self) -> Option<String> {
        self.log
            .borrow()
            .iter()
            .rev()
            .find_map(|line| line.strip_prefix("fetch https://github.com/"))
            .map(|url| url.split('/').nth(4).unwrap().to_string())
    }

    fn pacman_ran(&self) -> bool {
        self.log.borrow().iter().any(|line| line == "pacman -U")
    }

    fn downloaded(&self) -> bool {
        self.log
            .borrow()
            .iter()
            .any(|line| line.starts_with("fetch https://github.com/"))
    }

    fn restarted(&self) -> bool {
        self.log.borrow().iter().any(|line| line == "restart")
    }

    fn left_nothing_behind(&self) -> bool {
        std::fs::read_dir(&self.scratch).unwrap().count() == 0
    }
}

const BETAS: &[&str] = &["v0.2.0-beta.9", "v0.2.0-beta.8", "v0.2.0-beta.7"];

#[test]
fn versions_are_ordered_as_pacman_orders_them() {
    let in_order = [
        "0.1.2",
        "0.2.0-beta.9",
        "0.2.0-beta.10",
        "0.2.0",
        "0.2.1-beta.1",
        "0.10.0",
    ];
    for pair in in_order.windows(2) {
        assert!(version(pair[0]) < version(pair[1]), "{pair:?}");
    }
    // A build of `dev` is after the release it follows, before the next one.
    let build = Version::of_package("0.1.2.r4.gbd549b5-1").unwrap();
    assert!(version("0.1.2") < build);
    assert!(build < version("0.2.0-beta.1"));
}

#[test]
fn a_version_is_read_from_the_command_line_a_tag_or_pacman() {
    assert_eq!(version("v0.2.0-beta.7"), version("0.2.0-beta.7"));
    assert_eq!(version("0.2.0-beta.7").to_string(), "0.2.0-beta.7");
    assert_eq!(version("0.2.0").tag(), "v0.2.0");
    for wrong in [
        "",
        "0.2",
        "0.2.0.1",
        "0.2.0-beta",
        "0.2.0-beta.x",
        "0.2.0beta7",
        "dev-latest",
    ] {
        assert!(wrong.parse::<Version>().is_err(), "{wrong:?}");
    }
    assert_eq!(
        Version::of_tag("v0.2.0-beta.7"),
        Some(version("0.2.0-beta.7"))
    );
    assert_eq!(Version::of_tag("0.2.0"), None);
    assert_eq!(Version::of_tag("dev-latest"), None);
    assert_eq!(
        Version::of_package("0.2.0beta7-1"),
        Some(version("0.2.0-beta.7"))
    );
    assert_eq!(Version::of_package("0.2.0-1"), Some(version("0.2.0")));
    assert_eq!(
        Version::of_package("0.1.2.r4.gbd549b5-1")
            .unwrap()
            .to_string(),
        "0.1.2.r4.gbd549b5"
    );
    assert_eq!(Version::of_package("0.2.0"), None);
    assert_eq!(Version::of_package("nonsense-1"), None);
}

#[test]
fn the_package_is_named_as_the_releases_publish_it() {
    assert_eq!(
        version("0.2.0-beta.7").asset(),
        "vocaline-0.2.0beta7-1-x86_64.pkg.tar.zst"
    );
    assert_eq!(
        version("0.2.0").asset(),
        "vocaline-0.2.0-1-x86_64.pkg.tar.zst"
    );
}

#[test]
fn update_alone_on_a_beta_goes_to_the_latest_beta() {
    let rig = Rig::new("alone-beta", "0.2.0beta7-1", BETAS, "v0.1.2");
    let (result, out) = rig.run(Request::Same);
    result.unwrap();
    assert_eq!(rig.installed_tag().as_deref(), Some("v0.2.0-beta.9"));
    assert!(out.contains("installed: 0.2.0-beta.7"), "{out}");
    assert!(
        out.contains("installing: 0.2.0-beta.9 (beta, 312.4 MB)"),
        "{out}"
    );
    assert!(!out.contains("going back"), "{out}");
}

#[test]
fn update_alone_on_a_build_of_dev_follows_the_betas() {
    let rig = Rig::new("alone-build", "0.1.2.r4.gbd549b5-1", BETAS, "v0.1.2");
    let (result, out) = rig.run(Request::Same);
    result.unwrap();
    assert_eq!(rig.installed_tag().as_deref(), Some("v0.2.0-beta.9"));
    assert!(out.contains("installed: 0.1.2.r4.gbd549b5"), "{out}");
}

#[test]
fn update_alone_on_a_stable_release_stays_on_the_stable_ones() {
    let rig = Rig::new(
        "alone-stable",
        "0.1.2-1",
        &["v0.2.0-beta.9", "v0.1.2"],
        "v0.1.2",
    );
    let (result, out) = rig.run(Request::Same);
    result.unwrap();
    assert!(
        out.contains("nothing to do: 0.1.2 is already installed"),
        "{out}"
    );

    let rig = Rig::new(
        "alone-stable-new",
        "0.1.2-1",
        &["v0.2.0-beta.9", "v0.2.0", "v0.1.2"],
        "v0.2.0",
    );
    rig.run(Request::Same).0.unwrap();
    assert_eq!(rig.installed_tag().as_deref(), Some("v0.2.0"));
}

#[test]
fn beta_takes_the_latest_beta() {
    let rig = Rig::new(
        "beta",
        "0.1.2-1",
        &["v0.2.0-beta.9", "v0.2.0-beta.10", "v0.1.2"],
        "v0.1.2",
    );
    rig.run(Request::Beta).0.unwrap();
    assert_eq!(rig.installed_tag().as_deref(), Some("v0.2.0-beta.10"));
}

#[test]
fn beta_takes_the_latest_stable_release_when_it_is_above_the_betas() {
    let rig = Rig::new(
        "beta-above",
        "0.2.0beta7-1",
        &["v0.2.0", "v0.2.0-beta.10", "v0.2.0-beta.9"],
        "v0.2.0",
    );
    rig.run(Request::Beta).0.unwrap();
    assert_eq!(rig.installed_tag().as_deref(), Some("v0.2.0"));
}

#[test]
fn stable_takes_the_latest_stable_release_not_a_beta() {
    let rig = Rig::new(
        "stable",
        "0.1.2-1",
        &["v0.3.0-beta.1", "v0.2.0", "v0.1.2"],
        "v0.2.0",
    );
    rig.run(Request::Stable).0.unwrap();
    assert_eq!(rig.installed_tag().as_deref(), Some("v0.2.0"));
}

#[test]
fn going_back_to_the_stable_release_is_the_same_command() {
    let rig = Rig::new("back", "0.2.0beta7-1", BETAS, "v0.1.2");
    let (result, out) = rig.run(Request::Stable);
    result.unwrap();
    assert_eq!(rig.installed_tag().as_deref(), Some("v0.1.2"));
    assert!(
        out.contains(
            "installing: 0.1.2 (stable, 312.4 MB), older than what is installed: going back"
        ),
        "{out}"
    );
    assert!(rig.pacman_ran());
}

#[test]
fn version_goes_to_that_release_forward_or_back() {
    let rig = Rig::new("version", "0.2.0beta9-1", BETAS, "v0.1.2");
    rig.network.serve(
        &format!("{API}/releases/tags/v0.2.0-beta.7"),
        serde_json::to_vec(&published("v0.2.0-beta.7")).unwrap(),
    );
    let (result, out) = rig.run(Request::Version(version("0.2.0-beta.7")));
    result.unwrap();
    assert_eq!(rig.installed_tag().as_deref(), Some("v0.2.0-beta.7"));
    assert!(out.contains("going back"), "{out}");

    let rig = Rig::new("version-forward", "0.1.2-1", BETAS, "v0.1.2");
    rig.network.serve(
        &format!("{API}/releases/tags/v0.2.0-beta.8"),
        serde_json::to_vec(&published("v0.2.0-beta.8")).unwrap(),
    );
    rig.run(Request::Version(version("0.2.0-beta.8")))
        .0
        .unwrap();
    assert_eq!(rig.installed_tag().as_deref(), Some("v0.2.0-beta.8"));
}

#[test]
fn a_version_that_was_never_published_is_an_error() {
    let rig = Rig::new("unknown-version", "0.1.2-1", BETAS, "v0.1.2");
    let (result, _) = rig.run(Request::Version(version("0.9.0")));
    let error = result.unwrap_err();
    assert!(error.contains("v0.9.0"), "{error}");
    assert!(!rig.downloaded());
    assert!(rig.left_nothing_behind());
}

#[test]
fn the_newest_stable_release_is_found_behind_a_page_of_betas() {
    // The page holds betas only: the stable release is the one `releases/latest` names.
    let rig = Rig::new("behind", "0.2.0beta1-1", BETAS, "v0.1.2");
    rig.run(Request::Stable).0.unwrap();
    assert_eq!(rig.installed_tag().as_deref(), Some("v0.1.2"));
    assert!(
        rig.network
            .log
            .borrow()
            .iter()
            .any(|l| l.ends_with("releases/latest"))
    );
}

#[test]
fn a_release_that_is_neither_a_beta_nor_a_stable_one_is_ignored() {
    let mut page = vec![release("dev-latest", None), release("nightly-3", None)];
    page.push(published("v0.2.0-beta.7"));
    let mut draft = published("v0.2.0-beta.9");
    draft["draft"] = true.into();
    page.push(draft);
    // A beta whose package is not there (yet) is not a candidate either.
    page.push(serde_json::json!({ "tag_name": "v0.2.0-beta.8", "draft": false, "assets": [] }));
    let rig = Rig::new("ignored", "0.1.2.r4.gbd549b5-1", &[], "v0.1.2");
    rig.network.releases(&page, Some("v0.1.2"));
    rig.network.serve(&package_url("v0.2.0-beta.7"), PACKAGE);
    rig.run(Request::Same).0.unwrap();
    assert_eq!(rig.installed_tag().as_deref(), Some("v0.2.0-beta.7"));
}

#[test]
fn without_any_stable_release_yet_a_beta_is_still_found() {
    let rig = Rig::new("no-stable", "0.1.2.r4.gbd549b5-1", BETAS, "v0.1.2");
    // GitHub answers 404 to `releases/latest` while there is no stable release.
    rig.network.answers.borrow_mut().remove(LATEST);
    rig.run(Request::Same).0.unwrap();
    assert_eq!(rig.installed_tag().as_deref(), Some("v0.2.0-beta.9"));
}

#[test]
fn nothing_to_do_when_it_is_already_there() {
    let rig = Rig::new("already", "0.2.0beta9-1", BETAS, "v0.1.2");
    let (result, out) = rig.run(Request::Same);
    result.unwrap();
    assert_eq!(out, "nothing to do: 0.2.0-beta.9 is already installed\n");
    assert!(!rig.downloaded());
    assert!(!rig.pacman_ran());
    assert!(rig.left_nothing_behind());
}

#[test]
fn nothing_to_do_on_a_version_above_the_latest_release() {
    // Only `--stable` and `--version` go back.
    let rig = Rig::new("above", "0.3.0beta1-1", BETAS, "v0.1.2");
    for request in [Request::Same, Request::Beta] {
        let (result, out) = rig.run(request);
        result.unwrap();
        assert!(
            out.contains("nothing to do: 0.3.0-beta.1 is installed, newer than the latest release, 0.2.0-beta.9"),
            "{out}"
        );
    }
    assert!(!rig.pacman_ran());
}

#[test]
fn a_wrong_checksum_installs_nothing() {
    let rig = Rig::new("wrong-sum", "0.2.0beta7-1", BETAS, "v0.1.2");
    rig.network
        .serve(&package_url("v0.2.0-beta.9"), "not the package");
    let (result, out) = rig.run(Request::Same);
    let error = result.unwrap_err();
    assert!(
        error.contains("does not match the sha256 GitHub publishes"),
        "{error}"
    );
    assert!(error.contains("nothing was installed"), "{error}");
    assert!(!rig.pacman_ran());
    assert!(!out.contains("done:"), "{out}");
    assert!(rig.left_nothing_behind());
}

#[test]
fn a_download_that_fails_installs_nothing() {
    let rig = Rig::new("download-fails", "0.2.0beta7-1", BETAS, "v0.1.2");
    rig.network.fail(&package_url("v0.2.0-beta.9"));
    let (result, _) = rig.run(Request::Same);
    assert_eq!(result.unwrap_err(), "connection reset");
    assert!(!rig.pacman_ran());
    assert!(!rig.restarted());
    assert!(rig.left_nothing_behind());
}

#[test]
fn github_that_cannot_be_reached_is_an_error() {
    let rig = Rig::new("api-down", "0.2.0beta7-1", BETAS, "v0.1.2");
    rig.network.fail(LISTING);
    assert!(rig.run(Request::Same).0.is_err());
    assert!(!rig.downloaded());
    assert!(rig.left_nothing_behind());
}

#[test]
fn a_package_without_a_checksum_is_refused() {
    let rig = Rig::new("no-digest", "0.2.0beta7-1", &[], "v0.1.2");
    rig.network
        .releases(&[release("v0.2.0-beta.9", None)], Some("v0.1.2"));
    let (result, _) = rig.run(Request::Same);
    let error = result.unwrap_err();
    assert!(error.contains("publishes no sha256"), "{error}");
    assert!(!rig.downloaded());
    assert!(!rig.pacman_ran());
    assert!(rig.left_nothing_behind());
}

#[test]
fn a_checksum_that_is_not_a_sha256_is_refused() {
    for digest in ["sha1:abcdef", "sha256:abc", "md5:00"] {
        let rig = Rig::new("bad-digest", "0.2.0beta7-1", &[], "v0.1.2");
        rig.network
            .releases(&[release("v0.2.0-beta.9", Some(digest))], Some("v0.1.2"));
        let (result, _) = rig.run(Request::Same);
        assert!(
            result.unwrap_err().contains("publishes no sha256"),
            "{digest}"
        );
        assert!(!rig.downloaded());
    }
}

#[test]
fn pacman_refused_installs_nothing_and_leaves_the_service_alone() {
    let mut rig = Rig::new("pacman-refused", "0.2.0beta7-1", BETAS, "v0.1.2");
    rig.packages.refuses = true;
    let (result, out) = rig.run(Request::Same);
    assert!(result.unwrap_err().contains("pacman did not install"));
    assert!(rig.pacman_ran());
    assert!(!rig.restarted());
    assert!(!out.contains("done:"), "{out}");
    assert!(rig.left_nothing_behind());
}

#[test]
fn a_meeting_going_on_refuses_before_anything_is_fetched() {
    let rig = Rig::new("meeting", "0.2.0beta7-1", BETAS, "v0.1.2");
    *rig.daemon.answers.borrow_mut() = vec![Ok(Some(Busy::Meeting))];
    let (result, _) = rig.run(Request::Same);
    let error = result.unwrap_err();
    assert!(
        error.starts_with("a meeting is going on (recording, paused or still being written)"),
        "{error}"
    );
    assert!(rig.log.borrow().is_empty());
    assert!(rig.left_nothing_behind());
}

#[test]
fn a_meeting_that_starts_during_the_download_is_not_cut() {
    let rig = Rig::new("meeting-later", "0.2.0beta7-1", BETAS, "v0.1.2");
    *rig.daemon.answers.borrow_mut() = vec![Ok(None), Ok(Some(Busy::Meeting))];
    let (result, _) = rig.run(Request::Same);
    assert!(result.unwrap_err().starts_with("a meeting is going on"));
    assert!(rig.downloaded());
    assert!(!rig.pacman_ran());
    assert!(!rig.restarted());
    assert!(rig.left_nothing_behind());
}

#[test]
fn a_dictation_going_on_refuses() {
    let rig = Rig::new("dictation", "0.2.0beta7-1", BETAS, "v0.1.2");
    *rig.daemon.answers.borrow_mut() = vec![Ok(Some(Busy::Dictation))];
    let (result, _) = rig.run(Request::Same);
    assert!(result.unwrap_err().starts_with("a dictation is going on"));
    assert!(rig.log.borrow().is_empty());
}

#[test]
fn a_daemon_that_cannot_be_asked_refuses() {
    let rig = Rig::new("daemon-mute", "0.2.0beta7-1", BETAS, "v0.1.2");
    *rig.daemon.answers.borrow_mut() = vec![Err("the daemon does not answer".into())];
    assert!(rig.run(Request::Same).0.is_err());
    assert!(rig.log.borrow().is_empty());
}

#[test]
fn a_meeting_that_starts_while_pacman_asks_is_not_cut_by_the_restart() {
    let rig = Rig::new("meeting-pacman", "0.2.0beta7-1", BETAS, "v0.1.2");
    *rig.daemon.answers.borrow_mut() = vec![Ok(None), Ok(None), Ok(Some(Busy::Meeting))];
    let (result, out) = rig.run(Request::Same);
    result.unwrap();
    assert!(rig.pacman_ran());
    assert!(!rig.restarted());
    assert!(
        out.contains("not started again, so as not to cut a meeting that began")
            && out.contains("systemctl --user restart vocaline.service"),
        "{out}"
    );
}

#[test]
fn the_service_is_started_again_when_it_ran() {
    let rig = Rig::new("service-ran", "0.2.0beta7-1", BETAS, "v0.1.2");
    let (result, out) = rig.run(Request::Same);
    result.unwrap();
    let log = rig.log.borrow();
    assert_eq!(&log[log.len() - 3..], ["pacman -U", "setup", "restart"]);
    assert!(
        out.contains("done: vocaline 0.2.0-beta.9 is installed"),
        "{out}"
    );
    assert!(out.contains("vocaline.service started again"), "{out}");
}

#[test]
fn the_service_is_left_stopped_when_it_was_not_running() {
    let mut rig = Rig::new("service-stopped", "0.2.0beta7-1", BETAS, "v0.1.2");
    rig.unit.active = false;
    let (result, out) = rig.run(Request::Same);
    result.unwrap();
    assert!(rig.pacman_ran());
    assert!(!rig.restarted());
    assert!(
        out.contains("vocaline.service was not running: left so"),
        "{out}"
    );
}

#[test]
fn vocaline_not_installed_by_the_package_cannot_be_updated() {
    let mut rig = Rig::new("by-hand", "0.2.0beta7-1", BETAS, "v0.1.2");
    rig.packages.installed = None;
    let (result, _) = rig.run(Request::Same);
    let error = result.unwrap_err();
    assert!(error.contains("not installed by its package"), "{error}");
    assert!(error.contains("cannot be updated this way"), "{error}");
    assert!(rig.log.borrow().is_empty());
}

#[test]
fn without_a_terminal_it_refuses_and_prints_the_command_to_run() {
    let mut rig = Rig::new("no-terminal", "0.2.0beta7-1", BETAS, "v0.1.2");
    rig.terminal = false;
    let (result, _) = rig.run(Request::Same);
    let error = result.unwrap_err();
    assert!(
        error.ends_with("run this in a terminal: vocaline update --version 0.2.0-beta.9"),
        "{error}"
    );
    assert!(!rig.downloaded());
    assert!(!rig.pacman_ran());
    assert!(rig.left_nothing_behind());
}

#[test]
fn what_is_installed_is_what_was_checked_in_a_folder_nobody_else_can_enter() {
    let rig = Rig::new("what-is-checked", "0.2.0beta7-1", BETAS, "v0.1.2");
    rig.run(Request::Same).0.unwrap();
    assert_eq!(
        *rig.packages.installs.borrow(),
        vec![(PACKAGE.to_vec(), 0o700)]
    );
    assert!(rig.left_nothing_behind());
}

#[test]
fn a_setup_that_fails_is_said_and_the_service_is_started_again_all_the_same() {
    let mut rig = Rig::new("setup-fails", "0.2.0beta7-1", BETAS, "v0.1.2");
    rig.setup.fails = true;
    let (result, _) = rig.run(Request::Same);
    let error = result.unwrap_err();
    assert!(
        error.contains("0.2.0-beta.9 is installed, but `vocaline setup` failed"),
        "{error}"
    );
    assert!(rig.restarted());
}

#[test]
fn nothing_is_set_up_when_nothing_was_installed() {
    let mut rig = Rig::new("setup-not-run", "0.2.0beta7-1", BETAS, "v0.1.2");
    rig.packages.refuses = true;
    assert!(rig.run(Request::Same).0.is_err());
    assert!(!rig.log.borrow().iter().any(|line| line == "setup"));
}

#[test]
fn the_folder_of_an_update_that_was_killed_is_removed_and_no_other() {
    let base = scratch("stale");
    let dead = base.join(format!("{FOLDER}4294967295-1"));
    let running = base.join(format!("{FOLDER}{}-1", std::process::id()));
    let foreign = base.join("other-folder");
    let link = base.join(format!("{FOLDER}4294967294-1"));
    for folder in [&dead, &running, &foreign] {
        std::fs::create_dir_all(folder.join("inside")).unwrap();
    }
    std::os::unix::fs::symlink(&foreign, &link).unwrap();
    clear_stale(&base);
    assert!(!dead.exists());
    assert!(running.exists());
    assert!(foreign.join("inside").exists());
    assert!(link.symlink_metadata().is_ok(), "a link is not followed");
}

/// A daemon that answers each connection with the next of `answers`, and hands back what it
/// was asked.
fn daemon_answering(
    name: &str,
    answers: &'static [&'static str],
) -> (Socket, thread::JoinHandle<Vec<String>>) {
    let path = scratch(name).join("daemon.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let asked = thread::spawn(move || {
        let mut asked = Vec::new();
        for answer in answers {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&stream).read_line(&mut line).unwrap();
            stream.write_all(answer.as_bytes()).unwrap();
            asked.push(line.trim().to_string());
        }
        asked
    });
    (Socket(path), asked)
}

#[test]
fn no_daemon_answering_means_nothing_to_cut() {
    let socket = Socket(scratch("no-daemon").join("none.sock"));
    assert_eq!(socket.busy(), Ok(None));
}

#[test]
fn a_meeting_of_the_daemon_is_a_meeting() {
    let (socket, asked) = daemon_answering(
        "daemon-meeting",
        &[
            r#"{"meeting":12,"title":null,"status":"finishing","started_at":"2026-12-31T14:00:00+01:00","ended_at":null,"last":44,"behind_s":6,"keeps_sound":false,"voices_off":null,"problems":[],"every":"10m"}"#,
        ],
    );
    assert_eq!(socket.busy(), Ok(Some(Busy::Meeting)));
    assert_eq!(asked.join().unwrap(), ["meeting status"]);
}

#[test]
fn a_daemon_of_an_older_version_that_does_not_know_meeting_status_has_no_meeting() {
    let (socket, asked) = daemon_answering(
        "daemon-old",
        &[
            "{\"error\":\"unknown command: meeting status\"}\n",
            "{\"state\":\"idle\"}\n",
        ],
    );
    assert_eq!(socket.busy(), Ok(None));
    assert_eq!(asked.join().unwrap(), ["meeting status", "status"]);
}

#[test]
fn a_daemon_listening_is_a_dictation_going_on() {
    for state in ["loading", "listening", "stopping"] {
        let answers: &'static [&'static str] = match state {
            "loading" => &["{\"meeting\":null}\n", "{\"state\":\"loading\"}\n"],
            "listening" => &["{\"meeting\":null}\n", "{\"state\":\"listening\"}\n"],
            _ => &["{\"meeting\":null}\n", "{\"state\":\"stopping\"}\n"],
        };
        let (socket, _) = daemon_answering(&format!("daemon-{state}"), answers);
        assert_eq!(socket.busy(), Ok(Some(Busy::Dictation)), "{state}");
    }
}

#[test]
fn an_answer_the_daemon_gives_that_nothing_explains_refuses() {
    let (socket, _) = daemon_answering("daemon-garbage", &["not json\n"]);
    assert!(socket.busy().is_err());
}
