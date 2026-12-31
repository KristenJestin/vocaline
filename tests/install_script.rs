//! `install.sh`, run in a terminal of its own with fake commands: no network, no real package
//! manager, no real service.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const PACKAGE: &str = "a package";
/// The sha256 of `PACKAGE`.
const SUM: &str = "c0cd5ccfdb563a59366e33e73001b78fdb8cca5a6c48e2f90fffcde44b81f1f6";

/// A machine: what is in its `PATH`, and what the commands did.
struct Machine {
    path: PathBuf,
}

impl Drop for Machine {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn asset(version: &str, digest: &str) -> String {
    let tag = version.replace("beta", "-beta.");
    format!(
        "{{\n \"tag_name\": \"v{tag}\",\n \"assets\": [{{\n  \"digest\": {digest},\n  \
         \"browser_download_url\": \"https://github.com/KristenJestin/vocaline/releases/download/v{tag}/vocaline-{version}-1-x86_64.pkg.tar.zst\"\n }}]\n}}"
    )
}

fn published(version: &str) -> String {
    asset(version, &format!("\"sha256:{SUM}\""))
}

impl Machine {
    /// GitHub holds `releases` in its list, and `latest` as its stable one.
    fn new(name: &str, releases: &[String], latest: &str) -> Machine {
        let path =
            std::env::temp_dir().join(format!("vocaline-install-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        for folder in ["bin", "tmp"] {
            std::fs::create_dir_all(path.join(folder)).unwrap();
        }
        let machine = Machine { path };
        machine.write("list.json", &format!("[{}]", releases.join(",\n")));
        machine.write("latest.json", latest);
        machine.command("id", "echo 1000");
        machine.command("uname", "echo x86_64");
        // The address is the last word; what follows -o is the file.
        machine.command(
            "curl",
            &format!(
                r#"while [ $# -gt 1 ]; do [ "$1" = -o ] && to=$2; shift; done
echo "curl $1" >>"$LOG"
case "$1" in
  *per_page*) cat "$MACHINE/list.json" >"$to" ;;
  */latest) cat "$MACHINE/latest.json" >"$to" ;;
  *) printf '%s' '{PACKAGE}' >"$to" ;;
esac"#
            ),
        );
        machine.command(
            "sudo",
            r#"echo "sudo $1 $2 ${3##*/}" >>"$LOG"; [ -t 0 ] || exit 1; [ -f "$3" ]"#,
        );
        machine.command("pacman", "exit 1");
        machine.command("systemctl", r#"echo "systemctl $*" >>"$LOG""#);
        machine.vocaline("");
        machine
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.path.join(name), text).unwrap();
    }

    fn command(&self, name: &str, body: &str) {
        let file = self.path.join("bin").join(name);
        std::fs::write(&file, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn vocaline(&self, help: &str) {
        self.command(
            "vocaline",
            &format!(
                r#"case "$1" in
  --help) echo '{help}' ;;
  --version) echo 'vocaline 9.9.9' ;;
  *) echo "vocaline $*" >>"$LOG" ;;
esac"#
            ),
        );
    }

    /// Runs `… | sh -s -- <options>` in a terminal made by `script`, and says whether it
    /// succeeded, what it printed and what it ran.
    fn run(&self, options: &str) -> (bool, String, Vec<String>) {
        let mut command = Command::new("script");
        command
            .args(["-qec", &format!("cat \"$SCRIPT\" | sh -s -- {options}")])
            .arg("/dev/null");
        self.finish(command)
    }

    fn finish(&self, mut command: Command) -> (bool, String, Vec<String>) {
        let path = std::env::var("PATH").unwrap();
        let bin = self.path.join("bin");
        let output = command
            .env("PATH", format!("{}:{path}", bin.display()))
            .env("SHELL", "/bin/sh")
            .env("SCRIPT", script())
            .env("MACHINE", &self.path)
            .env("LOG", self.path.join("log"))
            .env("TMPDIR", self.path.join("tmp"))
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let log = std::fs::read_to_string(self.path.join("log")).unwrap_or_default();
        (
            output.status.success(),
            String::from_utf8_lossy(&output.stdout).to_string()
                + &String::from_utf8_lossy(&output.stderr),
            log.lines().map(str::to_string).collect(),
        )
    }

    fn left_nothing_behind(&self) -> bool {
        std::fs::read_dir(self.path.join("tmp")).unwrap().count() == 0
    }
}

fn script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("install.sh")
}

fn betas() -> Vec<String> {
    // GitHub does not give them in order.
    ["0.2.0beta9", "0.2.0beta17", "0.2.0beta16", "0.1.2"]
        .map(published)
        .to_vec()
}

const FROM_THE_PACKAGE: [&str; 4] = [
    "vocaline setup",
    "systemctl --user daemon-reload",
    "systemctl --user enable vocaline.service",
    "systemctl --user restart vocaline.service",
];

#[test]
fn a_new_machine_gets_the_stable_release_its_models_and_its_service() {
    let machine = Machine::new("stable", &betas(), &published("0.1.2"));
    let (done, out, log) = machine.run("");
    assert!(done, "{out}");
    assert_eq!(log[2], "sudo pacman -U vocaline-0.1.2-1-x86_64.pkg.tar.zst");
    assert_eq!(log[3..], FROM_THE_PACKAGE);
    assert!(out.contains("ready: vocaline 9.9.9"), "{out}");
    assert!(machine.left_nothing_behind());
}

#[test]
fn beta_takes_the_highest_beta_by_number() {
    let machine = Machine::new("beta", &betas(), &published("0.1.2"));
    let (done, out, log) = machine.run("--beta");
    assert!(done, "{out}");
    assert_eq!(
        log[2],
        "sudo pacman -U vocaline-0.2.0beta17-1-x86_64.pkg.tar.zst"
    );
}

#[test]
fn beta_takes_the_stable_release_above_the_betas() {
    let releases = ["0.2.0beta17", "0.2.0", "0.2.0beta9"].map(published);
    let machine = Machine::new("beta-stable", &releases, &published("0.2.0"));
    let (_, out, log) = machine.run("--beta");
    assert_eq!(
        log[2], "sudo pacman -U vocaline-0.2.0-1-x86_64.pkg.tar.zst",
        "{out}"
    );
}

#[test]
fn a_package_that_is_not_the_one_published_is_not_installed() {
    let wrong = asset("0.1.2", &format!("\"sha256:{}\"", "0".repeat(64)));
    let machine = Machine::new("wrong-sum", &[], &wrong);
    let (done, out, log) = machine.run("");
    assert!(!done);
    assert!(out.contains("does not match the sha256"), "{out}");
    assert_eq!(log.len(), 2, "{log:?}");
    assert!(machine.left_nothing_behind());
}

#[test]
fn a_package_without_a_sha256_is_not_even_downloaded() {
    let machine = Machine::new("no-sum", &[], &asset("0.1.2", "null"));
    let (done, out, log) = machine.run("");
    assert!(!done);
    assert!(out.contains("publishes no sha256"), "{out}");
    assert_eq!(log.len(), 1, "{log:?}");
}

#[test]
fn a_version_that_updates_itself_is_the_one_that_moves() {
    let machine = Machine::new("installed", &betas(), &published("0.1.2"));
    machine.command("pacman", "echo vocaline 0.2.0beta16-1");
    machine.vocaline("  update [--beta | --stable]");
    let (done, out, log) = machine.run("--beta");
    assert!(done, "{out}");
    assert_eq!(
        log,
        [
            "vocaline update --beta",
            "vocaline setup",
            "systemctl --user daemon-reload",
            "systemctl --user enable --now vocaline.service",
        ]
    );
}

#[test]
fn an_older_version_that_cannot_update_itself_is_replaced() {
    let machine = Machine::new("old", &betas(), &published("0.1.2"));
    machine.command("pacman", "echo vocaline 0.1.2-1");
    let (done, out, log) = machine.run("--beta");
    assert!(done, "{out}");
    assert_eq!(log[3..], FROM_THE_PACKAGE);
}

#[test]
fn pacman_that_refuses_leaves_the_service_alone() {
    let machine = Machine::new("refused", &betas(), &published("0.1.2"));
    machine.command("sudo", "exit 1");
    let (done, out, log) = machine.run("");
    assert!(!done);
    assert!(out.contains("pacman did not install"), "{out}");
    assert_eq!(log.len(), 2, "{log:?}");
}

#[test]
fn root_an_unknown_option_or_no_terminal_is_refused_before_anything() {
    let machine = Machine::new("refusals", &betas(), &published("0.1.2"));
    let (done, out, log) = machine.run("--alpha");
    assert!(!done && log.is_empty());
    assert!(out.contains("expected nothing or --beta"), "{out}");

    let mut command = Command::new("setsid");
    command.args(["--wait", "sh"]).arg(script());
    let (done, out, log) = machine.finish(command);
    assert!(!done && log.is_empty());
    assert!(out.contains("no terminal"), "{out}");

    machine.command("id", "echo 0");
    let (done, out, log) = machine.run("");
    assert!(!done && log.is_empty());
    assert!(out.contains("not as root"), "{out}");
}
