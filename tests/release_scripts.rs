//! The scripts under `tools/` that number the betas and choose which ones to delete, run on
//! temporary repositories and fake lists: no network, no real release, no real history.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

fn tool(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tools")
        .join(name)
}

/// A throwaway repository holding a Cargo.toml and the two lines of a PKGBUILD the scripts read.
struct Repo {
    path: PathBuf,
}

impl Repo {
    fn new(cargo_version: &str) -> Repo {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "vocaline-release-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(path.join("packaging/arch")).unwrap();
        let repo = Repo { path };
        repo.git(&["init", "--quiet", "--initial-branch=dev"]);
        repo.set_cargo_version(cargo_version);
        std::fs::write(
            repo.path.join("packaging/arch/PKGBUILD"),
            "pkgname=vocaline\npkgrel=1\narch=(x86_64)\n",
        )
        .unwrap();
        repo
    }

    fn git(&self, args: &[&str]) -> String {
        let output = Command::new("git")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
            ])
            .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
            .args(["-c", "core.hooksPath=/dev/null"])
            .args(args)
            .current_dir(&self.path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    fn set_cargo_version(&self, version: &str) {
        std::fs::write(
            self.path.join("Cargo.toml"),
            format!(
                "[package]\nname = \"vocaline\"\nversion = \"{version}\"\nedition = \"2024\"\n"
            ),
        )
        .unwrap();
    }

    fn commit(&self, subject: &str) -> String {
        self.git(&["add", "-A"]);
        self.git(&["commit", "--quiet", "--allow-empty", "-m", subject]);
        self.git(&["rev-parse", "HEAD"])
    }

    fn commits(&self, count: usize) {
        for index in 0..count {
            self.commit(&format!("chore(repo): change {index}"));
        }
    }

    fn tag(&self, name: &str) {
        self.git(&["tag", name]);
    }

    /// The script `name` with `args`, run in this repository.
    fn run(&self, name: &str, args: &[&str]) -> Output {
        let output = Command::new("bash")
            .arg(tool(name))
            .args(args)
            .current_dir(&self.path)
            .output()
            .unwrap();
        Output::from(output)
    }

    fn version(&self, what: &str) -> String {
        let output = self.run("version.sh", &[what]);
        assert!(output.ok, "version.sh {what}: {}", output.stderr);
        output.stdout
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

struct Output {
    ok: bool,
    stdout: String,
    stderr: String,
}

impl From<std::process::Output> for Output {
    fn from(output: std::process::Output) -> Output {
        Output {
            ok: output.status.success(),
            stdout: String::from_utf8(output.stdout)
                .unwrap()
                .trim_end()
                .to_string(),
            stderr: String::from_utf8(output.stderr)
                .unwrap()
                .trim_end()
                .to_string(),
        }
    }
}

/// A repository on the stable tag `v0.1.2`, whose Cargo.toml already says the next base.
fn after_a_release() -> Repo {
    let repo = Repo::new("0.1.2");
    repo.commit("feat(daemon): the last change of the release");
    repo.tag("v0.1.2");
    repo.set_cargo_version("0.2.0");
    repo
}

#[test]
fn the_first_commit_after_a_stable_tag_is_beta_1() {
    let repo = after_a_release();
    repo.commit("chore(repo): raise the base");
    assert_eq!(repo.version("version"), "0.2.0-beta.1");
}

#[test]
fn the_number_of_a_commit_and_of_the_next() {
    let repo = after_a_release();
    repo.commits(7);
    assert_eq!(repo.version("version"), "0.2.0-beta.7");
    repo.commit("fix(audio): a later change");
    assert_eq!(repo.version("version"), "0.2.0-beta.8");
}

#[test]
fn the_same_commit_always_has_the_same_number() {
    let repo = after_a_release();
    repo.commits(3);
    let first = repo.version("version");
    // Whatever is published meanwhile does not move it: a beta tag of this commit, of an earlier
    // one, or a build of the same commit repeated.
    repo.tag("v0.2.0-beta.3");
    repo.git(&["tag", "v0.2.0-beta.2", "HEAD~1"]);
    assert_eq!(repo.version("version"), first);
    assert_eq!(repo.version("version"), "0.2.0-beta.3");
}

#[test]
fn a_merge_counts_the_first_parents_only() {
    let repo = after_a_release();
    repo.commits(2);
    repo.git(&["switch", "--quiet", "--create", "feature"]);
    repo.commits(5);
    repo.git(&["switch", "--quiet", "dev"]);
    repo.commit("chore(repo): a change of dev");
    repo.git(&[
        "merge",
        "--quiet",
        "--no-ff",
        "-m",
        "Merge feature",
        "feature",
    ]);
    // Two commits, one more, the merge: the five of the branch are not counted.
    assert_eq!(repo.version("version"), "0.2.0-beta.4");
}

#[test]
fn a_pull_request_merge_made_by_github_builds_whatever_its_number() {
    let repo = after_a_release();
    repo.commits(2);
    repo.git(&["switch", "--quiet", "--create", "feature"]);
    repo.commits(3);
    repo.git(&["switch", "--quiet", "--detach", "dev"]);
    repo.git(&[
        "merge",
        "--quiet",
        "--no-ff",
        "-m",
        "Merge pull request",
        "feature",
    ]);
    assert_eq!(repo.version("version"), "0.2.0-beta.3");
    assert_eq!(repo.version("pkgver"), "0.2.0beta3");
    // The number says nothing about what is published: only a push to dev checks the base.
    assert!(repo.run("version.sh", &["check-base"]).ok);
}

#[test]
fn without_any_stable_tag_every_commit_is_counted() {
    let repo = Repo::new("0.2.0");
    repo.commits(4);
    assert_eq!(repo.version("version"), "0.2.0-beta.4");
}

#[test]
fn a_stable_tag_gives_the_plain_version() {
    let repo = after_a_release();
    repo.commits(2);
    repo.tag("v0.2.0");
    assert_eq!(repo.version("version"), "0.2.0");
    assert_eq!(repo.version("pkgver"), "0.2.0");
    assert_eq!(repo.version("tag"), "v0.2.0");
}

#[test]
fn a_beta_tag_on_the_commit_does_not_make_it_stable() {
    let repo = after_a_release();
    repo.commits(2);
    repo.tag("v0.2.0-beta.2");
    assert_eq!(repo.version("version"), "0.2.0-beta.2");
}

#[test]
fn a_stable_tag_that_is_not_the_version_of_cargo_toml_is_refused() {
    let repo = after_a_release();
    repo.commits(2);
    repo.tag("v0.3.0");
    let output = repo.run("version.sh", &["version"]);
    assert!(!output.ok);
    assert!(output.stderr.contains("0.3.0"), "{}", output.stderr);
    assert!(output.stderr.contains("0.2.0"), "{}", output.stderr);
}

#[test]
fn a_base_already_released_is_refused() {
    let repo = after_a_release();
    repo.commits(2);
    repo.tag("v0.2.0");
    repo.commit("feat(cli): the first change after the release");
    let output = repo.run("version.sh", &["check-base"]);
    assert!(!output.ok);
    assert!(output.stderr.contains("v0.2.0"), "{}", output.stderr);
    assert!(output.stderr.contains("raise"), "{}", output.stderr);
}

#[test]
fn a_base_not_released_yet_is_accepted() {
    let repo = after_a_release();
    repo.commits(2);
    assert!(repo.run("version.sh", &["check-base"]).ok);
}

#[test]
fn a_pull_request_is_not_blocked_by_a_released_base() {
    // The day after a release the base is not raised yet: the package of a pull request must
    // still get a version, only the push to dev asks for the raise.
    let repo = after_a_release();
    repo.commits(2);
    repo.tag("v0.2.0");
    repo.commit("fix(audio): a change of a pull request");
    assert_eq!(repo.version("version"), "0.2.0-beta.1");
    assert_eq!(repo.version("pkgver"), "0.2.0beta1");
}

#[test]
fn the_released_commit_itself_is_not_refused() {
    let repo = after_a_release();
    repo.commits(2);
    repo.tag("v0.2.0");
    assert!(repo.run("version.sh", &["check-base"]).ok);
}

#[test]
fn the_tag_and_the_version_shown_are_the_beta_with_a_dot() {
    let repo = after_a_release();
    repo.commits(7);
    assert_eq!(repo.version("tag"), "v0.2.0-beta.7");
    assert_eq!(repo.version("version"), "0.2.0-beta.7");
}

#[test]
fn the_version_of_the_package_is_the_beta_without_separators() {
    let repo = after_a_release();
    repo.commits(7);
    assert_eq!(repo.version("pkgver"), "0.2.0beta7");
}

#[test]
fn the_name_of_the_package_comes_from_the_version() {
    let repo = after_a_release();
    repo.commits(7);
    assert_eq!(
        repo.version("package"),
        "vocaline-0.2.0beta7-1-x86_64.pkg.tar.zst"
    );
    repo.tag("v0.2.0");
    assert_eq!(
        repo.version("package"),
        "vocaline-0.2.0-1-x86_64.pkg.tar.zst"
    );
}

#[test]
fn an_unknown_command_is_an_error() {
    let repo = after_a_release();
    repo.commits(1);
    assert!(!repo.run("version.sh", &["dance"]).ok);
    assert!(!repo.run("version.sh", &[]).ok);
}

#[test]
fn a_cargo_toml_that_is_not_a_plain_version_is_refused() {
    let repo = Repo::new("0.2.0-beta");
    repo.commits(1);
    assert!(!repo.run("version.sh", &["version"]).ok);
}

#[test]
fn the_notes_list_what_changed_since_the_beta_before() {
    let repo = after_a_release();
    repo.commits(2);
    repo.tag("v0.2.0-beta.2");
    repo.commit("fix(audio): the first change after it");
    let sha = repo.commit("feat(cli): the last change `with` \"quotes\" and $(a subshell)");
    let notes = repo.version("notes");
    assert!(notes.contains(&sha), "{notes}");
    assert!(
        notes.contains("fix(audio): the first change after it"),
        "{notes}"
    );
    assert!(
        notes.contains("feat(cli): the last change `with` \"quotes\" and $(a subshell)"),
        "{notes}"
    );
    assert!(!notes.contains("chore(repo): change"), "{notes}");
}

#[test]
fn a_beta_published_again_keeps_its_notes_since_the_beta_before() {
    // A run repeated once its own tag exists: that tag is not "the beta before".
    let repo = after_a_release();
    repo.commits(2);
    repo.tag("v0.2.0-beta.2");
    repo.commit("fix(audio): the change of the next beta");
    repo.tag("v0.2.0-beta.3");
    let notes = repo.version("notes");
    assert!(
        notes.contains("fix(audio): the change of the next beta"),
        "{notes}"
    );
    assert!(notes.contains("since 0.2.0-beta.2"), "{notes}");
}

#[test]
fn the_notes_of_a_first_beta_list_what_changed_since_the_stable_release() {
    let repo = after_a_release();
    repo.commit("feat(cli): the first change");
    let notes = repo.version("notes");
    assert!(notes.contains("feat(cli): the first change"), "{notes}");
    assert!(!notes.contains("the last change of the release"), "{notes}");
}

fn vercmp(left: &str, right: &str) -> i32 {
    let output = Command::new("vercmp").args([left, right]).output();
    match output {
        Ok(output) => String::from_utf8(output.stdout)
            .unwrap()
            .trim()
            .parse()
            .unwrap(),
        Err(_) if std::env::var_os("VOCALINE_REQUIRE_VERCMP").is_none() => {
            eprintln!(
                "vercmp (pacman) is not installed: the orders are checked in the package job"
            );
            i32::MIN
        }
        Err(error) => panic!("vercmp is required here and cannot run: {error}"),
    }
}

fn assert_older(older: &str, newer: &str) {
    match vercmp(older, newer) {
        i32::MIN => {}
        order => assert_eq!(order, -1, "{older} must be older than {newer}"),
    }
}

#[test]
fn pacman_orders_a_beta_before_its_stable_release() {
    assert_older("0.2.0beta7", "0.2.0");
    assert_older("0.1.2", "0.2.0beta1");
}

#[test]
fn pacman_orders_the_betas_by_number() {
    assert_older("0.2.0beta7", "0.2.0beta8");
    assert_older("0.2.0beta9", "0.2.0beta10");
}

#[test]
fn pacman_orders_the_betas_of_the_next_base_after_the_stable_release() {
    assert_older("0.2.0", "0.3.0beta1");
}

#[test]
fn the_other_spellings_would_come_after_the_stable_release() {
    // Why the package says `0.2.0beta7`: these two read as newer than the release they precede.
    assert_older("0.2.0", "0.2.0.beta7");
    assert_older("0.2.0", "0.2.0_beta7");
}

fn prune(tags: &[&str], keep: Option<&str>) -> Vec<String> {
    let mut command = Command::new("bash");
    command.arg(tool("prune-betas.sh"));
    command.args(keep);
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(tags.join("\n").as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut doomed: Vec<String> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    doomed.sort();
    doomed
}

#[test]
fn of_twelve_betas_the_two_oldest_are_deleted() {
    let betas: Vec<String> = (1..=12).rev().map(|n| format!("v0.2.0-beta.{n}")).collect();
    let tags: Vec<&str> = betas.iter().map(String::as_str).collect();
    assert_eq!(prune(&tags, None), ["v0.2.0-beta.1", "v0.2.0-beta.2"]);
}

#[test]
fn the_betas_are_ranked_by_number_not_by_spelling() {
    // beta.10 to beta.12 come before beta.2 in alphabetical order.
    let betas: Vec<String> = (1..=12).map(|n| format!("v0.2.0-beta.{n}")).collect();
    let tags: Vec<&str> = betas.iter().map(String::as_str).collect();
    let doomed = prune(&tags, None);
    assert!(
        !doomed.contains(&"v0.2.0-beta.10".to_string()),
        "{doomed:?}"
    );
    assert!(
        !doomed.contains(&"v0.2.0-beta.12".to_string()),
        "{doomed:?}"
    );
}

#[test]
fn the_betas_of_an_older_base_go_first() {
    let mut tags = vec!["v0.2.0-beta.40", "v0.2.0-beta.41"];
    let newer: Vec<String> = (1..=9).map(|n| format!("v0.3.0-beta.{n}")).collect();
    tags.extend(newer.iter().map(String::as_str));
    assert_eq!(prune(&tags, None), ["v0.2.0-beta.40"]);
}

#[test]
fn ten_betas_or_fewer_are_all_kept() {
    let betas: Vec<String> = (1..=10).map(|n| format!("v0.2.0-beta.{n}")).collect();
    let tags: Vec<&str> = betas.iter().map(String::as_str).collect();
    assert!(prune(&tags, None).is_empty());
    assert!(prune(&[], None).is_empty());
}

#[test]
fn a_stable_release_is_never_deleted() {
    let mut tags = vec!["v0.1.0", "v0.1.1", "v0.1.2", "v0.2.0", "v10.0.0"];
    let betas: Vec<String> = (1..=12).map(|n| format!("v0.2.0-beta.{n}")).collect();
    tags.extend(betas.iter().map(String::as_str));
    let doomed = prune(&tags, None);
    assert_eq!(doomed, ["v0.2.0-beta.1", "v0.2.0-beta.2"]);
    // Even asked to keep none, only the betas are candidates.
    let all = prune(&tags, Some("0"));
    assert_eq!(all.len(), 12, "{all:?}");
    assert!(all.iter().all(|tag| tag.contains("-beta.")), "{all:?}");
}

#[test]
fn a_tag_that_is_not_a_beta_is_never_deleted() {
    let mut tags = vec![
        "dev-latest",
        "latest",
        "v0.2.0-rc.1",
        "v0.2.0-beta",
        "v0.2.0-beta.",
        "v0.2.0-beta.7-rc",
        "v0.2.0-beta.07",
        "v0.2-beta.1",
        "x0.2.0-beta.1",
        "v0.2.0-beta.1 extra",
        "",
    ];
    let betas: Vec<String> = (1..=11).map(|n| format!("v0.2.0-beta.{n}")).collect();
    tags.extend(betas.iter().map(String::as_str));
    assert_eq!(prune(&tags, None), ["v0.2.0-beta.1"]);
}

#[test]
fn the_number_of_betas_to_keep_must_be_a_number() {
    let output = Command::new("bash")
        .arg(tool("prune-betas.sh"))
        .arg("many")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!output.status.success());
}
