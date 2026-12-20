//! Reading a previous release's project files and owned tags from its git
//! tag, with host git against a fixture checkout.
//!
//! Neutral names throughout: project `RelApp`, providers `P` and `Q`.

mod common;

use std::path::Path;

use common::git_fixture::{git, put};
use ignition_core::deploy::git_remote::HostGit;
use ignition_core::deploy::native_tags::read_provider;
use ignition_core::deploy::project_artifact::build_artifact;
use ignition_core::deploy::release_drift::{TreeRead, read_release_tree};
use ignition_core::error::CoreError;

const VIEW: &str = "com.inductiveautomation.perspective/views/V/view.json";
const VIEW_RES: &str = "com.inductiveautomation.perspective/views/V/resource.json";

fn atomic(item_path: &str) -> String {
    format!(r#"{{"tagType":"AtomicTag","dataType":"Int4","opcItemPath":"{item_path}"}}"#)
}

/// A checkout on `main` holding a one-view project, not yet committed.
fn repo_with_v1_project(dir: &Path) {
    git(dir, &["init", "-q", "-b", "main"]);
    repo_with_v1_project_files(dir);
}

fn commit_all(dir: &Path, message: &str) {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", message]);
}

fn names(providers: &[ignition_core::deploy::native_tags::NativeProvider]) -> Vec<&str> {
    providers.iter().map(|p| p.name.as_str()).collect()
}

#[tokio::test]
async fn reads_files_and_providers_at_a_tag() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path();
    repo_with_v1_project(repo);
    put(repo, "tags/P/T1.json", &atomic("ns=1;s=a"));
    commit_all(repo, "v1");
    git(repo, &["tag", "v1.0.0"]);
    // What the v1 tree digests to and reads as, taken while it is the work
    // tree and without the code under test.
    let v1_digest = build_artifact(repo).expect("v1 artifact").digest;
    let v1_provider = read_provider(repo, "P").expect("v1 provider");

    put(repo, VIEW, "{\"root\":{\"v\":2}}\n");
    put(repo, "tags/P/T1.json", &atomic("ns=1;s=b"));
    put(repo, "tags/P/T2.json", &atomic("ns=1;s=c"));
    commit_all(repo, "v2");
    let v2_digest = build_artifact(repo).expect("v2 artifact").digest;
    assert_ne!(v1_digest.members, v2_digest.members, "the fixture differs");
    let head = git(repo, &["rev-parse", "HEAD"]);

    let read = read_release_tree(&HostGit::new(), repo, "v1.0.0", &["P".to_string()])
        .await
        .expect("read");

    let TreeRead::Read(tree) = read else {
        panic!("the tag exists: {read:?}");
    };
    assert_eq!(tree.release, "v1.0.0");
    assert_eq!(tree.digest.members, v1_digest.members);
    assert_eq!(tree.providers, [v1_provider]);
    assert_eq!(
        tree.providers[0].nodes.keys().collect::<Vec<_>>(),
        ["T1"],
        "the v1 node only"
    );
    // The operator's checkout is untouched: same HEAD, clean work tree.
    assert_eq!(git(repo, &["rev-parse", "HEAD"]), head);
    assert_eq!(git(repo, &["status", "--porcelain"]), "");
}

#[tokio::test]
async fn a_missing_tag_is_tag_missing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path();
    repo_with_v1_project(repo);
    commit_all(repo, "v1");
    git(repo, &["tag", "v1.0.0"]);

    let read = read_release_tree(&HostGit::new(), repo, "v9.9.9", &[])
        .await
        .expect("read");

    assert!(matches!(read, TreeRead::TagMissing), "{read:?}");
}

#[tokio::test]
async fn a_provider_absent_at_the_tag_is_empty() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path();
    repo_with_v1_project(repo);
    put(repo, "tags/P/T1.json", &atomic("ns=1;s=a"));
    commit_all(repo, "v1");
    git(repo, &["tag", "v1.0.0"]);
    // `Q` exists only from v2 on.
    put(repo, "tags/Q/T9.json", &atomic("ns=1;s=z"));
    commit_all(repo, "v2");

    let read = read_release_tree(
        &HostGit::new(),
        repo,
        "v1.0.0",
        &["P".to_string(), "Q".to_string()],
    )
    .await
    .expect("read");

    let TreeRead::Read(tree) = read else {
        panic!("the tag exists: {read:?}");
    };
    assert_eq!(names(&tree.providers), ["P", "Q"]);
    assert!(!tree.providers[0].nodes.is_empty());
    assert!(tree.providers[1].nodes.is_empty());
    assert_eq!(tree.providers[1].groups, None);
}

#[tokio::test]
async fn a_legacy_layout_provider_is_an_error_not_empty() {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path();
    repo_with_v1_project(repo);
    // The module's legacy single-file layout: no `tags/Q/` directory.
    put(repo, "tags/Q.json", "{}");
    commit_all(repo, "v1");
    git(repo, &["tag", "v1.0.0"]);

    let err = read_release_tree(&HostGit::new(), repo, "v1.0.0", &["Q".to_string()])
        .await
        .expect_err("a legacy provider is not an absent one");

    assert!(matches!(err, CoreError::DeployTreeInvalid(_)), "{err}");
}

/// `--repo` may be a subdirectory of the git repository (a CI `repo-dir`):
/// the release is read from that subdirectory at the tag, never from the
/// repository root.
#[tokio::test]
async fn reads_a_checkout_in_a_subdirectory() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"]);
    put(root, "README.md", "the repository root holds no project\n");
    let repo = root.join("apps").join("rel app");
    repo_with_v1_project_files(&repo);
    put(&repo, "tags/P/T1.json", &atomic("ns=1;s=a"));
    commit_all(root, "v1");
    git(root, &["tag", "v1.0.0"]);
    let v1_digest = build_artifact(&repo).expect("v1 artifact").digest;
    let v1_provider = read_provider(&repo, "P").expect("v1 provider");

    put(&repo, VIEW, "{\"root\":{\"v\":2}}\n");
    commit_all(root, "v2");

    let read = read_release_tree(&HostGit::new(), &repo, "v1.0.0", &["P".to_string()])
        .await
        .expect("read");

    let TreeRead::Read(tree) = read else {
        panic!("the tag exists: {read:?}");
    };
    assert_eq!(tree.digest.members, v1_digest.members);
    assert_eq!(tree.providers, [v1_provider]);
}

/// A tag from before the project moved into the subdirectory holds nothing
/// there: no project, never an empty one.
#[tokio::test]
async fn a_tag_without_the_subdirectory_is_no_project() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"]);
    put(root, "README.md", "nothing yet\n");
    commit_all(root, "v1");
    git(root, &["tag", "v1.0.0"]);
    let repo = root.join("app");
    repo_with_v1_project_files(&repo);
    commit_all(root, "v2");

    let err = read_release_tree(&HostGit::new(), &repo, "v1.0.0", &[])
        .await
        .expect_err("no project at the path");

    assert!(matches!(err, CoreError::DeployTreeInvalid(_)), "{err}");
}

/// The files of [`repo_with_v1_project`], without a `git init`.
fn repo_with_v1_project_files(dir: &Path) {
    put(dir, "project.json", "{\"title\":\"RelApp\"}\n");
    put(dir, VIEW, "{\"root\":{\"v\":1}}\n");
    put(
        dir,
        VIEW_RES,
        "{\"scope\":\"G\",\"files\":[\"view.json\"]}\n",
    );
}
