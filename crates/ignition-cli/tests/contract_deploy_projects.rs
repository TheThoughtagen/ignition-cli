//! Binary-level contract for `ign deploy projects --check` (25-04, DPRJ-05).
//!
//! The check reads `deploy/project.yaml`, builds the artifact from the
//! checkout and compares it with the live project over GET requests only.
//! Every test here drives the real binary against a wiremock gateway and
//! asserts on what the gateway received as well as on the envelope.

mod common;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use common::verify_ign;
use serde_json::{Value, json};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const SCRIPT_RESOURCE: &str = r#"{"scope":"A","files":["code.py"],"attributes":{"enabled":true}}"#;
const CODE_V1: &[u8] = b"def f():\n    return 1\n";
const CODE_V2: &[u8] = b"def f():\n    return 2\n";

fn put(root: &Path, rel: &str, bytes: &[u8]) {
    let target = root.join(rel);
    std::fs::create_dir_all(target.parent().expect("parent")).expect("mkdir");
    std::fs::write(target, bytes).expect("write");
}

/// A project repo for project `CapApp`, deployable to `dev`, plus a targets
/// root holding `targets/dev.yaml` whose master profile is `dev`.
struct Fixture {
    _scratch: tempfile::TempDir,
    repo: PathBuf,
    targets: PathBuf,
    /// The master node's data directory; `projects/` exists and is empty.
    data: PathBuf,
}

fn fixture() -> Fixture {
    let scratch = tempfile::tempdir().expect("tempdir");
    let repo = scratch.path().join("repo");
    let targets = scratch.path().join("targets-root");
    let data = scratch.path().join("data");
    std::fs::create_dir_all(data.join("projects")).expect("data dir");
    put(
        &repo,
        "project.json",
        br#"{"title":"Cap App","enabled":true}"#,
    );
    put(
        &repo,
        "deploy/project.yaml",
        b"schema_version: 1\nproject: CapApp\nenvironments: [dev]\n",
    );
    put(
        &repo,
        "ignition/script-python/cap/resource.json",
        SCRIPT_RESOURCE.as_bytes(),
    );
    put(&repo, "ignition/script-python/cap/code.py", CODE_V1);
    // Not part of the artifact.
    put(&repo, "docs/notes.md", b"not shipped");
    // The host's own name: a confirmed run compares it with the name the
    // gateway reports over REST before it writes anything (25-14).
    put(
        &data,
        "config/resources/core/ignition/system-properties/config.json",
        br#"{"systemName":"capgw"}"#,
    );
    put(
        &targets,
        "targets/dev.yaml",
        format!(
            "schema_version: 1\ngateway: capgw\nmode: dev\nnodes:\n  master:\n    profile: dev\n    local:\n      data_dir: '{}'\n",
            data.display()
        )
        .as_bytes(),
    );
    Fixture {
        _scratch: scratch,
        repo,
        targets,
        data,
    }
}

/// An export zip of the project: the same members as the fixture repo with
/// `code` as the script body. `stamp` adds the volatile `lastModification`
/// attributes the gateway writes into `resource.json`, and the
/// `description` and `parent` keys it adds to `project.json`.
fn export_zip(code: &[u8], stamp: bool) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let opts = zip::write::SimpleFileOptions::default();
    let project = if stamp {
        r#"{"title":"Cap App","enabled":true,"description":"","parent":""}"#
    } else {
        r#"{"title":"Cap App","enabled":true}"#
    };
    let resource = if stamp {
        r#"{"scope":"A","files":["code.py"],"attributes":{"enabled":true,"lastModification":{"actor":"admin","timestamp":"2026-10-22T10:00:00Z"},"lastModificationSignature":"abc"}}"#
    } else {
        SCRIPT_RESOURCE
    };
    for (name, bytes) in [
        ("project.json", project.as_bytes()),
        (
            "ignition/script-python/cap/resource.json",
            resource.as_bytes(),
        ),
        ("ignition/script-python/cap/code.py", code),
    ] {
        writer.start_file(name, opts).expect("start");
        writer.write_all(bytes).expect("write");
    }
    writer.finish().expect("finish").into_inner()
}

async fn mount_list(server: &MockServer, names: &[&str]) {
    let items: Vec<Value> = names
        .iter()
        .map(|n| json!({"name": n, "enabled": true}))
        .collect();
    let total = items.len();
    Mock::given(method("GET"))
        .and(path("/data/api/v1/projects/list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "items": items,
            "metadata": {"total": total, "matching": total, "limit": -1, "offset": 0}
        })))
        .mount(server)
        .await;
}

async fn mount_find_found(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/data/api/v1/projects/find/CapApp"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"name": "CapApp", "title": "Cap App", "enabled": true})),
        )
        .mount(server)
        .await;
}

async fn mount_find_missing(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/data/api/v1/projects/find/CapApp"))
        .respond_with(
            ResponseTemplate::new(404).set_body_json(json!({"message": "Project not found"})),
        )
        .mount(server)
        .await;
}

async fn mount_export(server: &MockServer, zip: Vec<u8>) {
    Mock::given(method("GET"))
        .and(path("/data/api/v1/projects/export/CapApp"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(zip, "application/zip")
                .insert_header(
                    "Content-Disposition",
                    "attachment; filename=\"CapApp-export.zip\"",
                ),
        )
        .mount(server)
        .await;
}

fn check_args(fx: &Fixture, env: &str) -> Vec<String> {
    vec![
        "--json".into(),
        "deploy".into(),
        "projects".into(),
        "--env".into(),
        env.into(),
        "--release".into(),
        "v1.0.0".into(),
        "--check".into(),
        "--repo".into(),
        fx.repo.display().to_string(),
        "--targets".into(),
        fx.targets.display().to_string(),
    ]
}

fn run(server: &MockServer, args: &[String]) -> std::process::Output {
    let (_dir, mut cmd) = verify_ign(&server.uri());
    cmd.args(args).output().expect("spawn ign")
}

fn data_of(out: &std::process::Output) -> Value {
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let envelope: Value = serde_json::from_slice(&out.stdout).expect("envelope");
    assert_eq!(envelope["ok"], true);
    envelope["data"].clone()
}

async fn methods(server: &MockServer) -> Vec<(String, String)> {
    server
        .received_requests()
        .await
        .expect("request recording is on")
        .iter()
        .map(|r| (r.method.to_string(), r.url.path().to_string()))
        .collect()
}

fn assert_only_gets(requests: &[(String, String)]) {
    assert!(!requests.is_empty(), "the check must read the gateway");
    for (verb, url) in requests {
        assert_eq!(verb, "GET", "{url}: a check sends GET requests only");
    }
}

fn is_hex64(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[tokio::test]
async fn projects_check_reports_import() {
    let fx = fixture();
    let server = MockServer::start().await;
    mount_list(&server, &["CapApp"]).await;
    mount_find_found(&server).await;
    mount_export(&server, export_zip(CODE_V2, true)).await;

    // No release record: the first `ign` deploy of this project, which
    // differs from the gateway, needs its reason (D-12).
    let out = run(
        &server,
        &args_with(&fx, "v1.0.0", &["--allow-first-change", "adopt the repo"]),
    );
    let data = data_of(&out);
    assert_eq!(data["action"], "import");
    assert_eq!(data["allow_first_change"], "adopt the repo");
    assert!(data["previous_release"].is_null());
    assert_eq!(data["would_change"], true);
    assert_eq!(data["members"]["changed"], 1);
    assert_eq!(data["members"]["same"], 2);
    assert_eq!(data["members"]["added"], 0);
    assert_eq!(data["members"]["removed"], 0);
    assert_eq!(data["check"], true);
    assert_eq!(data["outcome"], "checked");
    assert_eq!(data["project"], "CapApp");
    assert_eq!(data["gateway"], "capgw");
    assert_eq!(data["release"], "v1.0.0");
    assert_eq!(data["env"], "dev");
    assert!(is_hex64(&data["artifact_sha256"]), "{data}");
    assert!(is_hex64(&data["live_sha256"]), "{data}");
    assert_ne!(data["artifact_sha256"], data["live_sha256"]);
    assert_eq!(data["removed"], json!([]));
    assert_eq!(data["ok"], true);
    assert!(data["slug"].is_null());
    assert_only_gets(&methods(&server).await);
}

/// K14: an unchanged project with no record plans the record only; once the
/// record names this release and this content, nothing is planned. The record
/// is written the way the last deploy left it, with the digest the first check
/// reported.
#[tokio::test]
async fn projects_check_reports_skip() {
    let fx = fixture();
    let server = MockServer::start().await;
    mount_list(&server, &["CapApp"]).await;
    mount_find_found(&server).await;
    mount_export(&server, export_zip(CODE_V1, true)).await;

    let first = data_of(&run(&server, &check_args(&fx, "dev")));
    assert_eq!(first["action"], "record");
    let sha = first["artifact_sha256"].as_str().expect("sha").to_string();
    put_record_sha(&fx, "v1.0.0", &sha);

    let out = run(&server, &check_args(&fx, "dev"));
    let data = data_of(&out);
    assert_eq!(data["action"], "skip");
    assert_eq!(data["would_change"], false);
    assert_eq!(data["artifact_sha256"], data["live_sha256"]);
    assert_eq!(data["recorded_sha256"], sha.as_str());
    assert_eq!(data["live_matches_last_deploy"], true);
    assert_eq!(data["warnings"], json!([]));
    assert_eq!(data["members"]["changed"], 0);
    assert_eq!(data["members"]["same"], 3);
    assert_only_gets(&methods(&server).await);
}

/// K14, D-12: the git module left the project as the repo has it, no record:
/// only the record is planned, and it counts as a change.
#[tokio::test]
async fn projects_check_reports_record() {
    let fx = fixture();
    let server = MockServer::start().await;
    mount_list(&server, &["CapApp"]).await;
    mount_find_found(&server).await;
    mount_export(&server, export_zip(CODE_V1, true)).await;

    let data = data_of(&run(&server, &check_args(&fx, "dev")));
    assert_eq!(data["action"], "record");
    assert_eq!(data["would_change"], true);
    assert_eq!(data["artifact_sha256"], data["live_sha256"]);
    assert!(data["previous_release"].is_null());
    assert!(data["recorded_sha256"].is_null());
    assert!(data["live_matches_last_deploy"].is_null());
    assert!(data["allow_first_change"].is_null());
    assert_only_gets(&methods(&server).await);

    // A newer release over unchanged content records the release too.
    put_record(&fx, "v0.9.0");
    let data = data_of(&run(&server, &check_args(&fx, "dev")));
    assert_eq!(data["action"], "record");
    assert_eq!(data["previous_release"], "v0.9.0");
}

/// D-12, V3: no record and a gateway project that differs: the check refuses
/// like the apply would, naming the gate, the project and the flag.
#[tokio::test]
async fn projects_check_first_deploy_change_refuses() {
    let fx = fixture();
    let server = MockServer::start().await;
    mount_list(&server, &["CapApp"]).await;
    mount_find_found(&server).await;
    mount_export(&server, export_zip(CODE_V2, true)).await;

    let out = run(&server, &check_args(&fx, "dev"));
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let err = error_of(&out);
    assert_eq!(err["error"]["code"], "destructive_change_refused");
    let message = err["error"]["message"].as_str().expect("message");
    for needle in ["first_deploy", "CapApp", "--allow-first-change"] {
        assert!(message.contains(needle), "{needle}: {message}");
    }
    assert_only_gets(&methods(&server).await);
}

/// The fixture repo as a git checkout whose `v0.9.0` tag holds the project as
/// it is now (script body `CODE_V1`), and a release record that names
/// `v0.9.0`: the gateway last received that release, and `--repo` can read it.
fn previous_release_in_repo(fx: &Fixture) {
    git_ignore_runs(fx);
    git_in(&fx.repo, &["add", "-A"]);
    git_in(&fx.repo, &["commit", "-q", "-m", "v0.9.0"]);
    git_in(&fx.repo, &["tag", "v0.9.0"]);
    put_record(fx, "v0.9.0");
}

/// The gateway holds a script body neither the recorded release nor this one
/// has: refused, naming the path and the flag; with the flag the check
/// completes and lists it.
#[tokio::test]
async fn projects_check_release_drift_refuses() {
    let fx = fixture();
    previous_release_in_repo(&fx);
    let server = MockServer::start().await;
    mount_list(&server, &["CapApp"]).await;
    mount_find_found(&server).await;
    mount_export(&server, export_zip(CODE_V2, true)).await;

    let out = run(&server, &check_args(&fx, "dev"));
    assert_eq!(out.status.code(), Some(2));
    let err = error_of(&out);
    assert_eq!(err["error"]["code"], "destructive_change_refused");
    let message = err["error"]["message"].as_str().expect("message");
    for needle in [
        "release_drift",
        "ignition/script-python/cap/code.py",
        "--allow-release-drift",
    ] {
        assert!(message.contains(needle), "{needle}: {message}");
    }
    assert_only_gets(&methods(&server).await);

    let args = args_with(
        &fx,
        "v1.0.0",
        &["--allow-release-drift", "the hotfix is void"],
    );
    let data = data_of(&run(&server, &args));
    assert_eq!(data["action"], "import");
    assert_eq!(data["live_matches_last_deploy"], false);
    assert_eq!(data["recorded_sha256"], "a".repeat(64));
    assert_eq!(
        data["release_drift"],
        json!({
            "status": "found",
            "reason": null,
            "previous_release": "v0.9.0",
            "files": ["ignition/script-python/cap/code.py"],
            "files_count": 1,
            "tags": [],
            "tags_count": 0,
            "allowed": "the hotfix is void",
            // The record's digest is a stand-in, not what the tag holds.
            "previous_release_digest_mismatch": true
        })
    );
    assert_only_gets(&methods(&server).await);
}

/// The gateway still holds the previous release and this one changes the
/// script: the previous release is read from its tag, the live project equals
/// it, and nothing drifted. The deploy is a plain import.
#[tokio::test]
async fn projects_check_release_drift_reports_none() {
    let fx = fixture();
    previous_release_in_repo(&fx);
    put(&fx.repo, "ignition/script-python/cap/code.py", CODE_V2);
    let server = MockServer::start().await;
    mount_list(&server, &["CapApp"]).await;
    mount_find_found(&server).await;
    mount_export(&server, export_zip(CODE_V1, true)).await;

    let data = data_of(&run(&server, &check_args(&fx, "dev")));
    assert_eq!(data["action"], "import");
    assert_eq!(data["release_drift"]["status"], "none");
    assert_eq!(data["release_drift"]["files_count"], 0);
    assert_eq!(
        data["release_drift"],
        json!({
            "status": "none",
            "reason": null,
            "previous_release": "v0.9.0",
            "files": [],
            "files_count": 0,
            "tags": [],
            "tags_count": 0,
            "allowed": null,
            "previous_release_digest_mismatch": true
        })
    );
    // The record's stand-in digest is not what the tag holds: a warning
    // names the tag and both digests.
    let warnings = data["warnings"].as_array().expect("warnings");
    assert!(
        warnings.iter().any(|w| {
            let w = w.as_str().unwrap_or_default();
            w.contains("v0.9.0") && w.contains(&"a".repeat(64))
        }),
        "{warnings:?}"
    );
    assert_only_gets(&methods(&server).await);
}

#[tokio::test]
async fn projects_check_reports_create() {
    let fx = fixture();
    let server = MockServer::start().await;
    mount_list(&server, &[]).await;
    mount_find_missing(&server).await;

    let out = run(&server, &check_args(&fx, "dev"));
    let data = data_of(&out);
    assert_eq!(data["action"], "create");
    assert_eq!(data["would_change"], true);
    assert!(data["live_sha256"].is_null());
    assert!(is_hex64(&data["artifact_sha256"]));
    assert_eq!(data["members"]["added"], 3);
    let requests = methods(&server).await;
    assert_only_gets(&requests);
    assert!(
        requests.iter().all(|(_, url)| !url.contains("/export/")),
        "an absent project has nothing to export: {requests:?}"
    );
}

/// The provider list the target answers: one record per name.
async fn mount_tag_providers(server: &MockServer, names: &[&str]) {
    let items: Vec<Value> = names
        .iter()
        .map(|n| json!({"name": n, "enabled": true, "type": "ignition/tag-provider"}))
        .collect();
    let total = items.len();
    Mock::given(method("GET"))
        .and(path("/data/api/v1/resources/list/ignition/tag-provider"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "items": items,
            "metadata": {"total": total, "matching": total, "limit": -1, "offset": 0}
        })))
        .mount(server)
        .await;
}

/// The native export of `provider` in the shape 8.3.6 answers: a `Provider`
/// root holding the given paths as nested folders of atomic tags.
async fn mount_tag_export(server: &MockServer, provider: &str, body: Value) {
    Mock::given(method("GET"))
        .and(path("/data/api/v1/tags/export"))
        .and(query_param("provider", provider))
        .and(query_param("type", "json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(server)
        .await;
}

/// A timer script that reads two tags, one of which the gateway lacks.
fn add_timer_reading_tags(fx: &Fixture) {
    put(
        &fx.repo,
        "ignition/timer/Poll/resource.json",
        br#"{"scope":"G","version":1,"files":["handleTimerEvent.py"],"attributes":{}}"#,
    );
    put(
        &fx.repo,
        "ignition/timer/Poll/handleTimerEvent.py",
        b"def handleTimerEvent():\n    system.tag.readBlocking([\"[default]Area/Present\", \"[default]Area/Absent\"])\n",
    );
}

/// A script whose only tag reference lies past the 16 MiB read limit, so the
/// part that is read holds none.
fn add_script_over_the_read_limit(fx: &Fixture) {
    add_script_over_the_read_limit_in(fx, "big");
}

/// [`add_script_over_the_read_limit`] in the script package directory `dir`.
fn add_script_over_the_read_limit_in(fx: &Fixture, dir: &str) {
    use ignition_core::deploy::project_tags::MEMBER_READ_MAX;
    put(
        &fx.repo,
        &format!("ignition/script-python/{dir}/resource.json"),
        br#"{"scope":"A","version":1,"files":["code.py"],"attributes":{}}"#,
    );
    let filler = MEMBER_READ_MAX as usize - 1;
    let mut code = "#".repeat(filler);
    code.push('\n');
    code.push_str("TAGS = [\"[default]Past/Limit\"]\n");
    put(
        &fx.repo,
        &format!("ignition/script-python/{dir}/code.py"),
        code.as_bytes(),
    );
}

#[tokio::test]
async fn projects_check_reports_a_missing_tag() {
    let fx = fixture();
    add_timer_reading_tags(&fx);
    let server = MockServer::start().await;
    mount_list(&server, &[]).await;
    mount_find_missing(&server).await;
    mount_tag_providers(&server, &["default"]).await;
    mount_tag_export(
        &server,
        "default",
        json!({
            "name": "",
            "tagType": "Provider",
            "tags": [{
                "name": "Area",
                "tagType": "Folder",
                "tags": [{"name": "Present", "tagType": "AtomicTag", "dataType": "Int4"}]
            }]
        }),
    )
    .await;

    let out = run(&server, &check_args(&fx, "dev"));
    let data = data_of(&out);
    assert_eq!(data["action"], "create");
    assert_eq!(
        data["missing_tags"],
        json!([{
            "path": "[default]Area/Absent",
            "files": ["ignition/timer/Poll/handleTimerEvent.py"]
        }])
    );
    assert_eq!(data["missing_tags_count"], 1);
    assert!(data["missing_tags_unavailable"].is_null(), "{data}");
    assert_eq!(data["missing_tags_unknown_providers"], json!([]));
    assert_only_gets(&methods(&server).await);
}

#[tokio::test]
async fn projects_check_lists_unmanaged() {
    let fx = fixture();
    let server = MockServer::start().await;
    mount_list(&server, &["CapApp", "Other", "Global"]).await;
    mount_find_found(&server).await;
    mount_export(&server, export_zip(CODE_V1, false)).await;

    let data = data_of(&run(&server, &check_args(&fx, "dev")));
    assert_eq!(data["unmanaged"], json!(["Global", "Other"]));
    assert_eq!(data["unmanaged_count"], 2);
    let requests = methods(&server).await;
    assert_only_gets(&requests);
    assert!(
        requests
            .iter()
            .all(|(_, url)| !url.contains("Other") && !url.contains("Global")),
        "other projects are listed by name and never read: {requests:?}"
    );
}

#[tokio::test]
async fn projects_check_reports_removed_members() {
    let fx = fixture();
    let server = MockServer::start().await;
    // The live project holds a member the repo lacks.
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let opts = zip::write::SimpleFileOptions::default();
    for (name, bytes) in [
        (
            "project.json",
            br#"{"title":"Cap App","enabled":true}"#.as_slice(),
        ),
        (
            "ignition/script-python/cap/resource.json",
            SCRIPT_RESOURCE.as_bytes(),
        ),
        ("ignition/script-python/cap/code.py", CODE_V1),
        ("ignition/script-python/old/code.py", b"gone"),
        (
            "ignition/script-python/old/resource.json",
            br#"{"files":["code.py"]}"#.as_slice(),
        ),
    ] {
        writer.start_file(name, opts).expect("start");
        writer.write_all(bytes).expect("write");
    }
    let live = writer.finish().expect("finish").into_inner();
    mount_list(&server, &["CapApp"]).await;
    mount_find_found(&server).await;
    mount_export(&server, live).await;

    let data = data_of(&run(
        &server,
        &args_with(&fx, "v1.0.0", &["--allow-first-change", "adopt"]),
    ));
    assert_eq!(data["action"], "import");
    assert_eq!(data["members"]["removed"], 2);
    assert_eq!(data["removed_count"], 2);
    assert_eq!(
        data["removed"],
        json!([
            "ignition/script-python/old/code.py",
            "ignition/script-python/old/resource.json"
        ])
    );
}

#[tokio::test]
async fn projects_check_env_not_listed() {
    let fx = fixture();
    // A target file for prod exists; the project file does not list it.
    put(
        &fx.targets,
        "targets/prod.yaml",
        std::fs::read(fx.targets.join("targets/dev.yaml"))
            .expect("dev target")
            .as_slice(),
    );
    let server = MockServer::start().await;

    let out = run(&server, &check_args(&fx, "prod"));
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.is_empty(), "a refusal leaves stdout empty");
    let err: Value = serde_json::from_slice(&out.stderr).expect("stderr envelope");
    assert_eq!(err["error"]["code"], "deploy_tree_invalid");
    assert!(
        err["error"]["message"]
            .as_str()
            .expect("message")
            .contains("deploy/project.yaml"),
        "{err}"
    );
    assert!(
        methods(&server).await.is_empty(),
        "the refusal comes before any request"
    );
}

#[tokio::test]
async fn projects_check_creates_no_ign_dir() {
    let fx = fixture();
    let server = MockServer::start().await;
    mount_list(&server, &["CapApp"]).await;
    mount_find_found(&server).await;
    mount_export(&server, export_zip(CODE_V2, true)).await;

    let out = run(
        &server,
        &args_with(&fx, "v1.0.0", &["--allow-first-change", "adopt"]),
    );
    data_of(&out);
    assert!(
        !fx.repo.join(".ign").exists(),
        "a check writes no run directory"
    );
    assert!(!fx.targets.join(".ign").exists());
    // The check also left the repo exactly as it was.
    assert!(!fx.repo.join("deploy/.ign").exists());
}

#[tokio::test]
async fn projects_check_targets_default_to_the_repo() {
    let fx = fixture();
    let server = MockServer::start().await;
    mount_list(&server, &["CapApp"]).await;
    mount_find_found(&server).await;
    mount_export(&server, export_zip(CODE_V1, true)).await;
    // Move the target file into the repo and drop `--targets`.
    let bytes = std::fs::read(fx.targets.join("targets/dev.yaml")).expect("target");
    put(&fx.repo, "targets/dev.yaml", &bytes);
    let mut args = check_args(&fx, "dev");
    let at = args.iter().position(|a| a == "--targets").expect("flag");
    args.drain(at..=at + 1);

    let data = data_of(&run(&server, &args));
    assert_eq!(data["action"], "record", "equal content, no record yet");
}

#[tokio::test]
async fn projects_check_missing_project_json_refuses() {
    let fx = fixture();
    std::fs::remove_file(fx.repo.join("project.json")).expect("rm");
    let server = MockServer::start().await;

    let out = run(&server, &check_args(&fx, "dev"));
    assert_eq!(out.status.code(), Some(2));
    let err: Value = serde_json::from_slice(&out.stderr).expect("stderr envelope");
    assert_eq!(err["error"]["code"], "deploy_tree_invalid");
    assert!(
        err["error"]["message"]
            .as_str()
            .expect("message")
            .contains("a project repo holds project.json at its root"),
        "{err}"
    );
    assert!(methods(&server).await.is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn projects_check_symlink_in_the_walk_refuses() {
    let fx = fixture();
    let outside = tempfile::tempdir().expect("outside");
    std::fs::write(outside.path().join("secret.txt"), b"secret").expect("write");
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        fx.repo.join("ignition/script-python/cap/link.py"),
    )
    .expect("symlink");
    let server = MockServer::start().await;

    let out = run(&server, &check_args(&fx, "dev"));
    assert_eq!(out.status.code(), Some(2));
    let err: Value = serde_json::from_slice(&out.stderr).expect("stderr envelope");
    assert_eq!(err["error"]["code"], "deploy_tree_invalid");
    let message = err["error"]["message"].as_str().expect("message");
    assert!(
        message.contains("ignition/script-python/cap/link.py"),
        "{message}"
    );
    assert!(!message.contains("secret"), "{message}");
    assert!(methods(&server).await.is_empty());
}

#[tokio::test]
async fn projects_check_human_lines() {
    let fx = fixture();
    let server = MockServer::start().await;
    mount_list(&server, &["CapApp", "Other"]).await;
    mount_find_found(&server).await;
    mount_export(&server, export_zip(CODE_V2, true)).await;
    let mut args = args_with(&fx, "v1.0.0", &["--allow-first-change", "adopt the repo"]);
    args.remove(0); // human mode

    let out = run(&server, &args);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).expect("utf-8");
    assert!(
        stdout.contains("project CapApp on capgw (env dev, release v1.0.0)"),
        "{stdout}"
    );
    assert!(stdout.contains("check: import (would change)"), "{stdout}");
    assert!(
        stdout.contains("release: v1.0.0 (last deployed by this tool: none)"),
        "{stdout}"
    );
    assert!(
        stdout.contains("first change allowed: adopt the repo"),
        "{stdout}"
    );
    assert!(stdout.contains("artifact sha256 "), "{stdout}");
    assert!(
        stdout.contains("members: 0 added, 1 changed, 0 removed, 2 same"),
        "{stdout}"
    );
    assert!(
        stdout.contains("other projects on the gateway: 1"),
        "{stdout}"
    );
}

/// Put the noise a real checkout carries into the fixture repo, and an
/// `.ignexclude` that removes a scratch script package that would otherwise
/// ship.
fn add_noise(repo: &Path) {
    put(repo, "tags/t.json", b"{}");
    put(repo, "images/i.png", b"png");
    put(
        repo,
        "ignition/script-python/cap/__pycache__/code.cpython-311.pyc",
        b"pyc",
    );
    put(repo, "ignition/script-python/cap/notes.txt", b"unlisted");
    put(repo, "ignition/.git/HEAD", b"ref: refs/heads/main");
    put(repo, ".ign/deploy/gw/run/export/x.zip", b"a previous run");
    put(
        repo,
        "ignition/script-python/scratch/resource.json",
        br#"{"files":["s.py"]}"#,
    );
    put(repo, "ignition/script-python/scratch/s.py", b"pass");
    put(repo, ".ignexclude", b"ignition/script-python/scratch/\n");
}

#[tokio::test]
async fn projects_check_reports_excluded() {
    let fx = fixture();
    add_noise(&fx.repo);
    let server = MockServer::start().await;
    mount_list(&server, &[]).await;
    mount_find_missing(&server).await;

    let data = data_of(&run(&server, &check_args(&fx, "dev")));
    assert_eq!(
        data["excluded"],
        json!([
            ".ign/",
            ".ignexclude",
            "deploy/",
            "docs/",
            "ignition/.git/",
            "ignition/script-python/cap/__pycache__/",
            "ignition/script-python/cap/notes.txt",
            "ignition/script-python/scratch/",
            "images/",
            "tags/"
        ])
    );
    assert_eq!(
        data["excluded_count"],
        data["excluded"].as_array().expect("array").len()
    );
    // Only the project.json, the descriptor and the listed script ship.
    assert_eq!(data["members"]["added"], 3);
    assert_only_gets(&methods(&server).await);
    // The run directory of an earlier deploy stays where it was.
    assert!(fx.repo.join(".ign/deploy/gw/run/export/x.zip").exists());
}

#[tokio::test]
async fn projects_check_ignexclude_changes_digest() {
    let fx = fixture();
    add_noise(&fx.repo);
    let server = MockServer::start().await;
    mount_list(&server, &[]).await;
    mount_find_missing(&server).await;

    let excluding = data_of(&run(&server, &check_args(&fx, "dev")));
    // Removing the line puts the scratch package into the artifact.
    std::fs::remove_file(fx.repo.join(".ignexclude")).expect("rm");
    let including = data_of(&run(&server, &check_args(&fx, "dev")));

    assert_ne!(
        excluding["artifact_sha256"], including["artifact_sha256"],
        "the scratch package is part of the artifact once nothing excludes it"
    );
    assert_eq!(including["members"]["added"], 5);
    let listed: Vec<&str> = including["excluded"]
        .as_array()
        .expect("array")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(!listed.contains(&"ignition/script-python/scratch/"));
}

#[tokio::test]
async fn projects_check_bad_ignexclude_refuses_before_any_request() {
    let fx = fixture();
    put(&fx.repo, ".ignexclude", b"docs/\n**/x\n");
    let server = MockServer::start().await;

    let out = run(&server, &check_args(&fx, "dev"));
    assert_eq!(out.status.code(), Some(2));
    let err: Value = serde_json::from_slice(&out.stderr).expect("stderr envelope");
    assert_eq!(err["error"]["code"], "deploy_tree_invalid");
    let message = err["error"]["message"].as_str().expect("message");
    assert!(message.contains(".ignexclude:2:1"), "{message}");
    assert!(methods(&server).await.is_empty());
}

#[tokio::test]
async fn projects_check_human_prints_the_excluded_count() {
    let fx = fixture();
    add_noise(&fx.repo);
    let server = MockServer::start().await;
    mount_list(&server, &[]).await;
    mount_find_missing(&server).await;
    let mut args = check_args(&fx, "dev");
    args.remove(0); // human mode

    let out = run(&server, &args);
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8(out.stdout).expect("utf-8");
    assert!(
        stdout.contains("excluded: 10 path(s) left out of the artifact"),
        "{stdout}"
    );
    assert!(
        stdout.contains("  ignition/script-python/scratch/"),
        "{stdout}"
    );
}

/// A repo file name holding an ESC byte must not reach the terminal raw: the
/// human output escapes it, and the JSON output carries it as a JSON escape.
#[cfg(unix)]
#[tokio::test]
async fn projects_check_human_escapes_control_characters_in_excluded_names() {
    let fx = fixture();
    put(&fx.repo, "tags\u{1b}[2J/t.json", b"{}");
    let server = MockServer::start().await;
    mount_list(&server, &[]).await;
    mount_find_missing(&server).await;

    let mut human = check_args(&fx, "dev");
    human.remove(0);
    let out = run(&server, &human);
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8(out.stdout).expect("utf-8");
    assert!(stdout.contains("  tags\\u{1b}[2J/"), "{stdout:?}");
    assert!(!stdout.contains('\u{1b}'), "no raw ESC in {stdout:?}");

    let data = data_of(&run(&server, &check_args(&fx, "dev")));
    let listed: Vec<&str> = data["excluded"]
        .as_array()
        .expect("array")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(listed.contains(&"tags\u{1b}[2J/"), "{listed:?}");
}

/// The human error line names the refused path; an ESC byte in that name is
/// written out, not sent to the terminal.
#[cfg(unix)]
#[tokio::test]
async fn projects_check_human_error_escapes_control_characters_in_a_path() {
    let fx = fixture();
    let outside = tempfile::tempdir().expect("outside");
    std::fs::write(outside.path().join("secret.txt"), b"secret").expect("write");
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        fx.repo.join("ignition/script-python/cap/l\u{1b}[2J.py"),
    )
    .expect("symlink");
    let server = MockServer::start().await;
    let mut args = check_args(&fx, "dev");
    args.remove(0); // human mode

    let out = run(&server, &args);
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8(out.stderr).expect("utf-8");
    assert!(stderr.contains("l\\u{1b}[2J.py"), "{stderr:?}");
    assert!(!stderr.contains('\u{1b}'), "no raw ESC in {stderr:?}");
    assert!(methods(&server).await.is_empty());
}

fn error_of(out: &std::process::Output) -> Value {
    assert!(out.stdout.is_empty(), "a refusal leaves stdout empty");
    serde_json::from_slice(&out.stderr).expect("stderr envelope")
}

/// DPRJ-04, D-11: a project the git module still manages is refused before
/// the gateway is contacted. Any `.git` entry counts, whatever its kind.
#[tokio::test]
async fn projects_check_git_dir_refuses() {
    let fx = fixture();
    std::fs::create_dir_all(fx.data.join("projects/CapApp/.git")).expect("git dir");
    let server = MockServer::start().await;

    let out = run(&server, &check_args(&fx, "dev"));
    assert_eq!(
        out.status.code(),
        Some(6),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let err = error_of(&out);
    assert_eq!(err["error"]["code"], "project_git_managed");
    let message = err["error"]["message"].as_str().expect("message");
    // 27-12: the refusal names the reason word (an empty `.git` has no HEAD).
    for needle in ["CapApp", "projects/CapApp/.git", "no_head"] {
        assert!(message.contains(needle), "{needle}: {message}");
    }
    assert!(
        methods(&server).await.is_empty(),
        "the refusal comes before any gateway request"
    );
}

#[tokio::test]
async fn projects_check_git_file_and_symlink_refuse_with_their_kind() {
    for (kind, make, reason) in [
        ("file", false, "not_directory"),
        ("symlink", true, "symlink"),
    ] {
        let fx = fixture();
        let project = fx.data.join("projects/CapApp");
        std::fs::create_dir_all(&project).expect("project dir");
        if make {
            #[cfg(unix)]
            std::os::unix::fs::symlink("/nonexistent", project.join(".git")).expect("symlink");
            #[cfg(not(unix))]
            continue;
        } else {
            std::fs::write(project.join(".git"), b"gitdir: ../x").expect("file");
        }
        let server = MockServer::start().await;
        let out = run(&server, &check_args(&fx, "dev"));
        assert_eq!(out.status.code(), Some(6), "{kind}");
        let err = error_of(&out);
        assert_eq!(err["error"]["code"], "project_git_managed", "{kind}");
        assert!(
            err["error"]["message"]
                .as_str()
                .expect("message")
                .contains(&format!("({reason})")),
            "{err}"
        );
        assert!(methods(&server).await.is_empty(), "{kind}");
    }
}

/// An existing project directory without `.git` proceeds to the gateway read.
#[tokio::test]
async fn projects_check_without_git_proceeds() {
    let fx = fixture();
    std::fs::create_dir_all(fx.data.join("projects/CapApp")).expect("project dir");
    let server = MockServer::start().await;
    mount_list(&server, &["CapApp"]).await;
    mount_find_found(&server).await;
    mount_export(&server, export_zip(CODE_V1, true)).await;
    let data = data_of(&run(&server, &check_args(&fx, "dev")));
    assert_eq!(data["action"], "record", "equal content, no record yet");
    assert_only_gets(&methods(&server).await);
}

/// A `data/projects` that does not exist is an unreadable host, not "no git".
#[tokio::test]
async fn projects_check_missing_projects_dir_is_transport_failed() {
    let fx = fixture();
    std::fs::remove_dir(fx.data.join("projects")).expect("rmdir");
    let server = MockServer::start().await;

    let out = run(&server, &check_args(&fx, "dev"));
    assert_eq!(out.status.code(), Some(4));
    let err = error_of(&out);
    assert_eq!(err["error"]["code"], "transport_failed");
    assert!(
        err["error"]["message"]
            .as_str()
            .expect("message")
            .contains("nodes.master"),
        "{err}"
    );
    assert!(methods(&server).await.is_empty());
}

/// Research F3: a master node that declares neither `ssh` nor `local` cannot
/// be probed, so the verb refuses before any gateway contact.
#[tokio::test]
async fn projects_check_no_host_access_refuses() {
    let fx = fixture();
    put(
        &fx.targets,
        "targets/dev.yaml",
        b"schema_version: 1\ngateway: capgw\nmode: dev\nnodes:\n  master:\n    profile: dev\n",
    );
    let server = MockServer::start().await;

    let out = run(&server, &check_args(&fx, "dev"));
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let err = error_of(&out);
    assert_eq!(err["error"]["code"], "deploy_tree_invalid");
    assert!(
        err["error"]["message"]
            .as_str()
            .expect("message")
            .contains("set ssh or local; this verb needs host access"),
        "{err}"
    );
    assert!(methods(&server).await.is_empty());
}

/// I3: a target whose ssh node declares a read login. Neither key variable is
/// set, so building the host fails before any contact and the refusal names
/// the variable of the login that path chose.
fn put_read_login_target(fx: &Fixture) {
    put(
        &fx.targets,
        "ssh/dev.known_hosts",
        b"gw.example.test ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIPinnedPinnedPinnedPinnedPinnedPinnedPinned\n",
    );
    put(
        &fx.targets,
        "targets/dev.yaml",
        b"schema_version: 1\ngateway: capgw\nmode: dev\nnodes:\n  master:\n    profile: dev\n    ssh:\n      host: gw.example.test\n      user: deploy\n      key_env: IGN_TEST_MAIN_LOGIN_KEY\n      os: linux\n      data_dir: /opt/ignition/data\n      known_hosts: ssh/dev.known_hosts\n      read:\n        user: reader\n        key_env: IGN_TEST_READ_LOGIN_KEY\n        home: /home/deploy\n",
    );
    put(
        &fx.targets,
        "targets/rig.yaml",
        b"schema_version: 1\ngateway: riggw\nmode: dev\nrehearsal: true\nnodes:\n  master:\n    profile: rig\n    gateway_name: rig\n    local:\n      data_dir: /nonexistent\n",
    );
}

/// The ssh-setup refusal of `args` and the key variable it names.
fn login_refusal(server: &MockServer, args: &[String]) -> String {
    let (_dir, mut cmd) = verify_ign(&server.uri());
    cmd.env_remove("IGN_TEST_MAIN_LOGIN_KEY")
        .env_remove("IGN_TEST_READ_LOGIN_KEY");
    let out = cmd.args(args).output().expect("spawn ign");
    let err = error_of(&out);
    assert_eq!(err["error"]["code"], "transport_failed", "{err}");
    let message = err["error"]["message"]
        .as_str()
        .expect("message")
        .to_string();
    let main = message.contains("IGN_TEST_MAIN_LOGIN_KEY");
    let read = message.contains("IGN_TEST_READ_LOGIN_KEY");
    assert!(main != read, "exactly one login is named: {message}");
    if read { "read" } else { "main" }.to_string()
}

/// I3: `--check`, `--check --rollback-run` and the `--env` reads of
/// `--rehearse` log in with the read login; an apply and a `--rollback-run`
/// undo log in with the main one. Nothing is contacted.
#[tokio::test]
async fn projects_read_only_paths_use_the_read_login() {
    let fx = fixture();
    put_read_login_target(&fx);
    let server = MockServer::start().await;
    let hash = artifact_hash(&fx);
    let run = "20261015T142233Z-a1b2c3";
    let mut rehearse = check_args(&fx, "dev");
    rehearse.retain(|a| a != "--check");
    rehearse.extend([
        "--rehearse".to_string(),
        "rig".to_string(),
        "--yes".to_string(),
    ]);
    for (what, args, want) in [
        ("--check", check_args(&fx, "dev"), "read"),
        (
            "--check --rollback-run",
            rollback_args(&fx, run, &["--check"]),
            "read",
        ),
        ("--rehearse", rehearse, "read"),
        (
            "apply",
            args_with(&fx, "v1.0.0", &["--artifact-sha256", &hash, "--yes"])
                .into_iter()
                .filter(|a| a != "--check")
                .collect(),
            "main",
        ),
        (
            "--rollback-run",
            rollback_args(&fx, run, &["--yes"]),
            "main",
        ),
    ] {
        assert_eq!(login_refusal(&server, &args), want, "{what}");
    }
    assert!(methods(&server).await.is_empty());
}

/// The human refusal names the entry and what to do about it. The project
/// name in it has passed the `deploy/project.yaml` name check, which refuses
/// control characters, so the line carries no raw terminal escape; the error
/// path escapes them in any case (25-06).
#[tokio::test]
async fn projects_check_human_git_refusal_names_the_entry() {
    let fx = fixture();
    std::fs::create_dir_all(fx.data.join("projects/CapApp/.git")).expect("git dir");
    let server = MockServer::start().await;
    let mut args = check_args(&fx, "dev");
    args.remove(0); // human mode

    let out = run(&server, &args);
    assert_eq!(out.status.code(), Some(6));
    let stderr = String::from_utf8(out.stderr).expect("utf-8");
    assert!(stderr.contains("projects/CapApp/.git"), "{stderr}");
    assert!(stderr.contains("no_head"), "{stderr}");
    assert!(stderr.contains("hint:"), "{stderr}");
    assert!(!stderr.contains("remove this project"), "{stderr}");
    assert!(methods(&server).await.is_empty());
}

/// Write the release record `ign` left for `CapApp` on the fixture's master
/// node (a local node: below the data directory).
fn put_record(fx: &Fixture, release: &str) {
    put_record_sha(fx, release, &"a".repeat(64));
}

/// [`put_record`] naming the live project whose script body is `code`: the
/// gateway still holds what the last deploy left.
fn put_live_record(fx: &Fixture, release: &str, code: &[u8]) {
    put_record_sha(fx, release, &export_sha(&export_zip(code, true)));
}

/// [`put_record`] naming the artifact digest the last deploy left.
fn put_record_sha(fx: &Fixture, release: &str, artifact_sha256: &str) {
    use ignition_core::deploy::projects::ReleaseRecord;
    let record = ReleaseRecord {
        schema_version: 1,
        gateway: "capgw".to_string(),
        project: "CapApp".to_string(),
        release: release.to_string(),
        artifact_sha256: artifact_sha256.to_string(),
        run_id: "20261020T101500Z-ab12".to_string(),
        deployed_at: "2026-10-20T10:15:00Z".to_string(),
    };
    put(
        &fx.data,
        "ign-deploy/capgw/projects/CapApp/release.json",
        &record.to_bytes(),
    );
}

/// `check_args` with another `--release` and extra flags.
fn args_with(fx: &Fixture, release: &str, extra: &[&str]) -> Vec<String> {
    let mut args = check_args(fx, "dev");
    let at = args.iter().position(|a| a == "--release").expect("flag") + 1;
    args[at] = release.to_string();
    args.extend(extra.iter().map(|s| (*s).to_string()));
    args
}

/// D-03, V3: a release older than the one the gateway last received refuses
/// in the check, before any gateway request.
#[tokio::test]
async fn projects_check_downgrade_refuses() {
    let fx = fixture();
    put_record(&fx, "v1.2.0");
    let server = MockServer::start().await;

    let out = run(&server, &args_with(&fx, "v1.1.0", &[]));
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let err = error_of(&out);
    assert_eq!(err["error"]["code"], "destructive_change_refused");
    let message = err["error"]["message"].as_str().expect("message");
    for needle in ["downgrade", "CapApp", "--allow-downgrade"] {
        assert!(message.contains(needle), "{needle}: {message}");
    }
    assert!(
        methods(&server).await.is_empty(),
        "the refusal comes before any gateway request"
    );
}

#[tokio::test]
async fn projects_check_downgrade_allowed() {
    let fx = fixture();
    put_record(&fx, "v1.2.0");
    let server = MockServer::start().await;
    mount_list(&server, &["CapApp"]).await;
    mount_find_found(&server).await;
    mount_export(&server, export_zip(CODE_V1, true)).await;

    let data = data_of(&run(
        &server,
        &args_with(&fx, "v1.1.0", &["--allow-downgrade"]),
    ));
    assert_eq!(data["allow_downgrade"], true);
    assert_eq!(data["previous_release"], "v1.2.0");
    assert_eq!(data["release"], "v1.1.0");
    assert_only_gets(&methods(&server).await);
}

#[tokio::test]
async fn projects_check_equal_release_allowed() {
    let fx = fixture();
    put_record(&fx, "v1.2.0");
    let server = MockServer::start().await;
    mount_list(&server, &["CapApp"]).await;
    mount_find_found(&server).await;
    mount_export(&server, export_zip(CODE_V1, true)).await;

    let data = data_of(&run(&server, &args_with(&fx, "v1.2.0", &[])));
    assert_eq!(data["allow_downgrade"], false);
    assert_eq!(data["previous_release"], "v1.2.0");
}

#[tokio::test]
async fn projects_check_newer_release_reports_the_previous_one() {
    let fx = fixture();
    put_record(&fx, "v1.2.0-rc.1");
    let server = MockServer::start().await;
    mount_list(&server, &["CapApp"]).await;
    mount_find_found(&server).await;
    mount_export(&server, export_zip(CODE_V1, true)).await;

    let data = data_of(&run(&server, &args_with(&fx, "v1.2.0", &[])));
    assert_eq!(data["previous_release"], "v1.2.0-rc.1");
}

/// V4: the tag is validated before any host or gateway contact.
#[tokio::test]
async fn projects_check_bad_release_refuses() {
    for bad in ["banana", "1.0", "vv1.0.0", ""] {
        let fx = fixture();
        // A host that would refuse if it were reached.
        std::fs::remove_dir(fx.data.join("projects")).expect("rmdir");
        let server = MockServer::start().await;
        let out = run(&server, &args_with(&fx, bad, &[]));
        assert_eq!(out.status.code(), Some(2), "{bad:?}");
        let err = error_of(&out);
        assert_eq!(err["error"]["code"], "invalid_input", "{bad:?}");
        assert!(
            err["error"]["message"]
                .as_str()
                .expect("message")
                .contains("--release"),
            "{err}"
        );
        assert!(methods(&server).await.is_empty(), "{bad:?}");
    }
}

/// A record that cannot be trusted refuses; it is never read as absent.
#[tokio::test]
async fn projects_check_corrupt_record_refuses() {
    let fx = fixture();
    put(
        &fx.data,
        "ign-deploy/capgw/projects/CapApp/release.json",
        b"{\"schema_version\":1}",
    );
    let server = MockServer::start().await;
    let out = run(&server, &args_with(&fx, "v1.1.0", &["--allow-downgrade"]));
    assert_eq!(out.status.code(), Some(6));
    let err = error_of(&out);
    assert_eq!(err["error"]["code"], "deploy_run_invalid");
    assert!(
        err["error"]["message"]
            .as_str()
            .expect("message")
            .contains("ign-deploy/capgw/projects/CapApp/release.json"),
        "{err}"
    );
    assert!(methods(&server).await.is_empty());
}

#[tokio::test]
async fn projects_check_overlong_first_change_reason_refuses() {
    let fx = fixture();
    let server = MockServer::start().await;
    let long = "x".repeat(501);
    for reason in [long.as_str(), ""] {
        let out = run(
            &server,
            &args_with(&fx, "v1.0.0", &["--allow-first-change", reason]),
        );
        assert_eq!(out.status.code(), Some(2), "{} chars", reason.len());
        assert_eq!(error_of(&out)["error"]["code"], "invalid_input");
    }
    assert!(methods(&server).await.is_empty());
}

/// The human check says what the apply would do for the record-only case, and
/// prints the release drift line.
#[tokio::test]
async fn projects_check_human_record_and_drift_lines() {
    let fx = fixture();
    let server = MockServer::start().await;
    mount_list(&server, &["CapApp"]).await;
    mount_find_found(&server).await;
    mount_export(&server, export_zip(CODE_V1, true)).await;
    let mut args = check_args(&fx, "dev");
    args.remove(0); // human mode

    let out = run(&server, &args);
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8(out.stdout).expect("utf-8");
    assert!(
        stdout.contains("check: record the release only (no project change)"),
        "{stdout}"
    );
    assert!(
        stdout.contains("release: v1.0.0 (last deployed by this tool: none)"),
        "{stdout}"
    );
    assert!(
        stdout.contains("release drift: not checked (no_release_record)"),
        "{stdout}"
    );

    put_record(&fx, "v0.9.0");
    let out = run(&server, &args);
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8(out.stdout).expect("utf-8");
    assert!(
        stdout.contains("release: v1.0.0 (last deployed by this tool: v0.9.0)"),
        "{stdout}"
    );
    // The live project is this release, so nothing drifted.
    assert!(stdout.contains("release drift: none"), "{stdout}");
}

/// The repo's `project.json` with a `parent`.
fn set_repo_parent(fx: &Fixture, parent: &str) {
    put(
        &fx.repo,
        "project.json",
        format!(r#"{{"title":"Cap App","enabled":true,"parent":"{parent}"}}"#).as_bytes(),
    );
}

/// `projects/list` with full records (parent, inheritable, invalidParent).
async fn mount_list_records(server: &MockServer, items: Vec<Value>) {
    let total = items.len();
    Mock::given(method("GET"))
        .and(path("/data/api/v1/projects/list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "items": items,
            "metadata": {"total": total, "matching": total, "limit": -1, "offset": 0}
        })))
        .mount(server)
        .await;
}

/// K6 a, D-05: a parent the gateway does not list refuses
/// `project_parent_invalid` with reason `missing`, before any export and with
/// nothing but GET requests sent.
#[tokio::test]
async fn projects_check_parent_missing_refuses() {
    let fx = fixture();
    set_repo_parent(&fx, "ParentProject");
    let server = MockServer::start().await;
    mount_list(&server, &["CapApp"]).await;
    mount_find_found(&server).await;
    mount_export(&server, export_zip(CODE_V1, true)).await;

    let out = run(&server, &check_args(&fx, "dev"));
    assert_eq!(
        out.status.code(),
        Some(6),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let err = error_of(&out);
    assert_eq!(err["error"]["code"], "project_parent_invalid");
    let message = err["error"]["message"].as_str().expect("message");
    for needle in ["CapApp", "ParentProject", "missing"] {
        assert!(message.contains(needle), "{needle}: {message}");
    }
    let requests = methods(&server).await;
    assert!(
        requests.iter().all(|(_, url)| !url.contains("/export/")),
        "no project export before the refusal: {requests:?}"
    );
    assert_only_gets(&requests);
}

/// A present, inheritable parent passes and is reported.
#[tokio::test]
async fn projects_check_parent_present_passes() {
    let fx = fixture();
    set_repo_parent(&fx, "ParentProject");
    let server = MockServer::start().await;
    mount_list_records(
        &server,
        vec![
            json!({"name": "ParentProject", "enabled": true, "inheritable": true, "invalidParent": false}),
            json!({"name": "CapApp", "enabled": true}),
        ],
    )
    .await;
    mount_find_found(&server).await;
    mount_export(&server, export_zip(CODE_V1, true)).await;

    let out = run(
        &server,
        &args_with(&fx, "v1.0.0", &["--allow-first-change", "adopt the repo"]),
    );
    let data = data_of(&out);
    assert_eq!(data["parent"], "ParentProject");
    assert_eq!(data["action"], "import");
    assert_only_gets(&methods(&server).await);
}

// ---------------------------------------------------------------------------
// The guarded apply (25-11): DPRJ-01, DPRJ-03.
// ---------------------------------------------------------------------------

/// The canonical digest of the artifact the fixture repo builds: what
/// `--check --json` reports as `artifact_sha256`.
fn artifact_hash(fx: &Fixture) -> String {
    ignition_core::deploy::project_artifact::build_artifact(&fx.repo)
        .expect("the fixture builds")
        .digest
        .sha256
}

/// Make the fixture repo a git work tree that ignores `.ign/`, as the run
/// directory's guard requires.
fn git_ignore_runs(fx: &Fixture) {
    let status = std::process::Command::new("git")
        .args(["init", "-q"])
        .arg(&fx.repo)
        .status()
        .expect("git runs");
    assert!(status.success());
    put(&fx.repo, ".gitignore", b".ign/\n");
}

/// `check_args` as a deploy: no `--check`, the reviewed hash, `--yes`.
fn apply_args(fx: &Fixture, release: &str, hash: Option<&str>, yes: bool) -> Vec<String> {
    let mut args = args_with(fx, release, &[]);
    args.retain(|a| a != "--check");
    if let Some(hash) = hash {
        args.push("--artifact-sha256".into());
        args.push(hash.into());
    }
    if yes {
        args.push("--yes".into());
    }
    args
}

/// The export answers `before` until the import was received and `after`
/// from then on: a gateway that holds the old project until it is replaced.
struct ExportAfterImport {
    imported: Arc<AtomicBool>,
    before: Vec<u8>,
    after: Vec<u8>,
}

impl Respond for ExportAfterImport {
    fn respond(&self, _request: &Request) -> ResponseTemplate {
        let zip = if self.imported.load(Ordering::SeqCst) {
            self.after.clone()
        } else {
            self.before.clone()
        };
        ResponseTemplate::new(200)
            .set_body_raw(zip, "application/zip")
            .insert_header(
                "Content-Disposition",
                "attachment; filename=\"CapApp-export.zip\"",
            )
    }
}

/// The import answer of the real gateway (C8c); receiving it flips the
/// export.
struct ImportAnswer {
    imported: Arc<AtomicBool>,
}

impl Respond for ImportAnswer {
    fn respond(&self, _request: &Request) -> ResponseTemplate {
        self.imported.store(true, Ordering::SeqCst);
        ResponseTemplate::new(200)
            .set_body_json(json!({"success": true, "changes": [{"name": "CapApp"}]}))
    }
}

/// The designers list body for `(user, project, address)` sessions.
fn designers_body(sessions: &[(&str, &str, &str)]) -> Value {
    let items: Vec<Value> = sessions
        .iter()
        .enumerate()
        .map(|(i, (user, project, address))| {
            json!({
                "id": format!("d-{i}"),
                "user": user,
                "project": project,
                "address": address,
                "uptime": 1,
                "lastcomm": 1,
                "timeout": 1,
                "memory": {},
            })
        })
        .collect();
    json!({
        "items": items,
        "metadata": {"total": items.len(), "matching": items.len(), "limit": -1, "offset": 0}
    })
}

/// `gateway-info` answering `name` at `priority` (a lower number wins).
async fn mount_gateway_name(server: &MockServer, name: &str, priority: u8) {
    Mock::given(method("GET"))
        .and(path("/data/api/v1/gateway-info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "name": name,
            "deploymentMode": "dev",
            "ignitionVersion": "8.3.6 (b2026042713)"
        })))
        .with_priority(priority)
        .mount(server)
        .await;
}

/// The Designer list answering `sessions`. Mounted at the default priority,
/// so it wins over the empty list [`mount_deployable`] leaves behind.
async fn mount_designers(server: &MockServer, sessions: &[(&str, &str, &str)]) {
    Mock::given(method("GET"))
        .and(path("/data/api/v1/designers"))
        .respond_with(ResponseTemplate::new(200).set_body_json(designers_body(sessions)))
        .mount(server)
        .await;
}

/// A gateway that holds `before` (or no project) until `import?overwrite=` is
/// posted, then holds `after`. `list` names the project when it exists.
async fn mount_deployable(server: &MockServer, before: Option<Vec<u8>>, after: Vec<u8>) {
    let imported = Arc::new(AtomicBool::new(false));
    let overwrite = before.is_some();
    // The gateway is the one the fixture names, unless a test mounts another
    // name ahead of this one.
    mount_gateway_name(server, "capgw", 10).await;
    // No Designer session is open unless a test mounts one.
    Mock::given(method("GET"))
        .and(path("/data/api/v1/designers"))
        .respond_with(ResponseTemplate::new(200).set_body_json(designers_body(&[])))
        .with_priority(10)
        .mount(server)
        .await;
    match &before {
        Some(_) => {
            mount_list(server, &["CapApp"]).await;
            mount_find_found(server).await;
        }
        None => {
            mount_list(server, &[]).await;
            mount_find_missing(server).await;
        }
    }
    Mock::given(method("GET"))
        .and(path("/data/api/v1/projects/export/CapApp"))
        .respond_with(ExportAfterImport {
            imported: imported.clone(),
            before: before.unwrap_or_else(|| after.clone()),
            after,
        })
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/data/api/v1/projects/import/CapApp"))
        .and(query_param(
            "overwrite",
            if overwrite { "true" } else { "false" },
        ))
        .respond_with(ImportAnswer { imported })
        .mount(server)
        .await;
}

fn run_dirs(fx: &Fixture) -> Vec<PathBuf> {
    let root = fx.repo.join(".ign/deploy/capgw");
    match std::fs::read_dir(&root) {
        Ok(entries) => entries.map(|e| e.expect("entry").path()).collect(),
        Err(_) => Vec::new(),
    }
}

fn position(requests: &[(String, String)], verb: &str, needle: &str) -> Vec<usize> {
    requests
        .iter()
        .enumerate()
        .filter(|(_, (v, p))| v == verb && p.contains(needle))
        .map(|(i, _)| i)
        .collect()
}

/// DPRJ-03, K15, V5: the live project is saved before the import, the import
/// is verified by canonical hash and the release is recorded.
#[tokio::test]
async fn projects_apply_imports_and_records() {
    let fx = fixture();
    git_ignore_runs(&fx);
    put_live_record(&fx, "v1.0.0", CODE_V2);
    let hash = artifact_hash(&fx);
    let server = MockServer::start().await;
    let old = export_zip(CODE_V2, true);
    mount_deployable(&server, Some(old.clone()), export_zip(CODE_V1, true)).await;

    let out = run(&server, &apply_args(&fx, "v1.1.0", Some(&hash), true));
    let data = data_of(&out);
    assert_eq!(data["outcome"], "imported");
    assert_eq!(data["ok"], true);
    assert_eq!(data["check"], false);
    assert_eq!(data["record_written"], true);
    assert_eq!(data["artifact_sha256"], hash.as_str());
    let run_id = data["run_id"].as_str().expect("run id").to_string();
    assert_eq!(data["run_dir"], format!(".ign/deploy/capgw/{run_id}"));

    // The run directory holds the audit files and the pre-image.
    let dir = fx.repo.join(".ign/deploy/capgw").join(&run_id);
    for file in ["run.json", "plan.json", "events.ndjson", "result.json"] {
        assert!(dir.join(file).is_file(), "{file}");
    }
    let saved = dir.join("export/CapApp.zip");
    assert_eq!(std::fs::read(&saved).expect("pre-image"), old);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(mode(&saved), 0o600);
        assert_eq!(mode(&dir.join("export")), 0o700);
        assert_eq!(mode(&dir), 0o700);
    }
    let run_json: Value =
        serde_json::from_slice(&std::fs::read(dir.join("run.json")).expect("run.json"))
            .expect("run.json is json");
    assert_eq!(run_json["release"], "v1.1.0");
    assert_eq!(run_json["allow_downgrade"], false);
    assert_eq!(run_json["artifact_sha256"], hash.as_str());

    // The record names this release, this artifact and this run.
    use ignition_core::deploy::projects::ReleaseRecord;
    let bytes = std::fs::read(
        fx.data
            .join("ign-deploy/capgw/projects/CapApp/release.json"),
    )
    .expect("record");
    let record = ReleaseRecord::parse(&bytes, "release.json", "capgw", "CapApp").expect("parses");
    assert_eq!(record.release, "v1.1.0");
    assert_eq!(record.artifact_sha256, hash);
    assert_eq!(record.run_id, run_id);

    // Export before import, import once, the read-back after it.
    let requests = methods(&server).await;
    let exports = position(&requests, "GET", "/export/");
    let imports = position(&requests, "POST", "/import/");
    assert_eq!(imports.len(), 1, "{requests:?}");
    assert!(
        exports.iter().filter(|i| **i < imports[0]).count() >= 2,
        "plan and pre-image exports precede the import: {requests:?}"
    );
    assert!(
        exports.iter().any(|i| *i > imports[0]),
        "the project is read back: {requests:?}"
    );
    assert_eq!(requests.iter().filter(|(v, _)| v == "POST").count(), 1);
}

/// D-13, K10: an absent project is created with `overwrite=false`, no
/// pre-image, through the same guard and hash gate.
#[tokio::test]
async fn projects_apply_creates_absent() {
    let fx = fixture();
    git_ignore_runs(&fx);
    let hash = artifact_hash(&fx);
    let server = MockServer::start().await;
    mount_deployable(&server, None, export_zip(CODE_V1, true)).await;

    let out = run(&server, &apply_args(&fx, "v1.0.0", Some(&hash), true));
    let data = data_of(&out);
    assert_eq!(data["outcome"], "created");
    assert_eq!(data["ok"], true);
    assert_eq!(data["record_written"], true);
    let dirs = run_dirs(&fx);
    assert_eq!(dirs.len(), 1);
    assert!(
        !dirs[0].join("export").exists(),
        "an absent project has no pre-image"
    );
    assert!(
        fx.data
            .join("ign-deploy/capgw/projects/CapApp/release.json")
            .is_file()
    );
    let requests = methods(&server).await;
    let imports = position(&requests, "POST", "/import/");
    assert_eq!(imports.len(), 1, "{requests:?}");
    assert!(
        position(&requests, "GET", "/export/")
            .iter()
            .all(|i| *i > imports[0]),
        "no export before the create: {requests:?}"
    );
}

/// SC-1, D-01: a hash that is not the artifact's is refused with nothing
/// contacted, not the gateway and not the host.
#[tokio::test]
async fn projects_apply_hash_mismatch_uploads_nothing() {
    let fx = fixture();
    git_ignore_runs(&fx);
    let server = MockServer::start().await;
    mount_deployable(
        &server,
        Some(export_zip(CODE_V2, true)),
        export_zip(CODE_V1, true),
    )
    .await;

    let zeros = "0".repeat(64);
    let out = run(&server, &apply_args(&fx, "v1.0.0", Some(&zeros), true));
    assert_eq!(
        out.status.code(),
        Some(6),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let err = error_of(&out);
    assert_eq!(err["error"]["code"], "project_hash_mismatch");
    let message = err["error"]["message"].as_str().expect("message");
    for needle in ["CapApp", zeros.as_str(), artifact_hash(&fx).as_str()] {
        assert!(message.contains(needle), "{needle}: {message}");
    }
    assert!(
        methods(&server).await.is_empty(),
        "nothing is requested before the hash passes"
    );
    assert!(run_dirs(&fx).is_empty());
    assert!(!fx.repo.join(".ign").exists());
}

/// Decision C: an unattended apply names the artifact it reviewed.
#[tokio::test]
async fn projects_apply_needs_hash_noninteractive() {
    let fx = fixture();
    git_ignore_runs(&fx);
    let server = MockServer::start().await;

    let out = run(&server, &apply_args(&fx, "v1.0.0", None, true));
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let err = error_of(&out);
    assert_eq!(err["error"]["code"], "invalid_input");
    let message = err["error"]["message"].as_str().expect("message");
    assert!(message.contains("--artifact-sha256"), "{message}");
    assert!(
        !err["error"]["hint"]
            .as_str()
            .unwrap_or_default()
            .contains("--file"),
        "a flag refusal does not point at --file"
    );
    assert!(methods(&server).await.is_empty());
    assert!(!fx.repo.join(".ign").exists());
}

/// 26-05: make the fixture own tag provider `PlantA` (one new tag and its
/// settings file).
fn own_plant_a(fx: &Fixture) {
    put(
        &fx.repo,
        "deploy/project.yaml",
        b"schema_version: 1\nproject: CapApp\nenvironments: [dev]\ntag_providers: [PlantA]\n",
    );
    put(
        &fx.repo,
        "deploy/tag-providers/PlantA.json",
        br#"{"schema_version": 1, "enabled": true, "config": {}}"#,
    );
    put(
        &fx.repo,
        "tags/PlantA/Line1/Speed.json",
        br#"{"dataType":"Int4","tagType":"AtomicTag","value":3,"valueSource":"memory"}"#,
    );
}

/// 26-05, Decision C for owned tags: an unattended apply of a project that
/// owns tag providers names the tag content it reviewed too; a different
/// one, or a malformed one, is refused with nothing contacted.
#[tokio::test]
async fn projects_apply_needs_tags_hash_noninteractive() {
    let fx = fixture();
    own_plant_a(&fx);
    git_ignore_runs(&fx);
    let server = MockServer::start().await;
    let artifact = artifact_hash(&fx);

    let out = run(&server, &apply_args(&fx, "v1.0.0", Some(&artifact), true));
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let err = error_of(&out);
    assert_eq!(err["error"]["code"], "invalid_input");
    let message = err["error"]["message"].as_str().expect("message");
    assert!(message.contains("--tags-sha256"), "{message}");
    assert!(message.contains("data.tags.tags_sha256"), "{message}");
    assert!(
        err["error"]["hint"]
            .as_str()
            .unwrap_or_default()
            .contains("flag value"),
        "{err}"
    );

    let zeros = "0".repeat(64);
    let mut args = apply_args(&fx, "v1.0.0", Some(&artifact), true);
    args.extend(["--tags-sha256".to_string(), zeros.clone()]);
    let out = run(&server, &args);
    assert_eq!(out.status.code(), Some(6));
    let err = error_of(&out);
    assert_eq!(err["error"]["code"], "project_hash_mismatch");
    let message = err["error"]["message"].as_str().expect("message");
    assert!(message.contains("tags_sha256"), "{message}");
    assert!(message.contains(&zeros), "{message}");

    let mut args = apply_args(&fx, "v1.0.0", Some(&artifact), true);
    args.extend([
        "--tags-sha256".to_string(),
        zeros.to_uppercase().replace('0', "A"),
    ]);
    let out = run(&server, &args);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(error_of(&out)["error"]["code"], "invalid_input");

    assert!(methods(&server).await.is_empty(), "nothing is requested");
    assert!(!fx.repo.join(".ign").exists());
}

/// The hash is 64 lowercase hex characters, or the input is refused before
/// anything is contacted.
#[tokio::test]
async fn projects_apply_bad_hash_format() {
    let fx = fixture();
    git_ignore_runs(&fx);
    let server = MockServer::start().await;
    let upper = artifact_hash(&fx).to_uppercase();

    for bad in [upper.as_str(), "abc", &"g".repeat(64)] {
        let out = run(&server, &apply_args(&fx, "v1.0.0", Some(bad), true));
        assert_eq!(
            out.status.code(),
            Some(2),
            "{bad}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(error_of(&out)["error"]["code"], "invalid_input", "{bad}");
    }
    assert!(methods(&server).await.is_empty());
}

/// The guard: without `--yes` the plan is the refusal, and nothing but reads
/// reached the gateway.
#[tokio::test]
async fn projects_apply_needs_yes() {
    let fx = fixture();
    git_ignore_runs(&fx);
    put_live_record(&fx, "v1.0.0", CODE_V2);
    let hash = artifact_hash(&fx);
    let server = MockServer::start().await;
    mount_deployable(
        &server,
        Some(export_zip(CODE_V2, true)),
        export_zip(CODE_V1, true),
    )
    .await;

    let out = run(&server, &apply_args(&fx, "v1.1.0", Some(&hash), false));
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let err = error_of(&out);
    assert_eq!(err["error"]["code"], "confirmation_required");
    let message = err["error"]["message"].as_str().expect("message");
    for needle in ["CapApp", "import", hash.as_str(), "capgw", "v1.1.0"] {
        assert!(message.contains(needle), "{needle}: {message}");
    }
    assert_only_gets(&methods(&server).await);
    assert!(run_dirs(&fx).is_empty());
    assert!(!fx.repo.join(".ign").exists());
}

/// K14: this release is already recorded and the project is the artifact:
/// nothing is written, not even a run directory.
#[tokio::test]
async fn projects_apply_skip_writes_nothing() {
    let fx = fixture();
    git_ignore_runs(&fx);
    let hash = artifact_hash(&fx);
    put_record_sha(&fx, "v1.1.0", &hash);
    let server = MockServer::start().await;
    mount_deployable(
        &server,
        Some(export_zip(CODE_V1, true)),
        export_zip(CODE_V1, true),
    )
    .await;

    let out = run(&server, &apply_args(&fx, "v1.1.0", Some(&hash), true));
    let data = data_of(&out);
    assert_eq!(data["outcome"], "skipped");
    assert_eq!(data["ok"], true);
    assert!(data["run_id"].is_null());
    assert_eq!(data["record_written"], false);
    assert!(!fx.repo.join(".ign").exists());
    assert_only_gets(&methods(&server).await);
}

/// K14, D-12: the project already is the artifact and no record names this
/// release: only the record is written.
#[tokio::test]
async fn projects_apply_record_only() {
    let fx = fixture();
    git_ignore_runs(&fx);
    let hash = artifact_hash(&fx);
    let server = MockServer::start().await;
    mount_deployable(
        &server,
        Some(export_zip(CODE_V1, true)),
        export_zip(CODE_V1, true),
    )
    .await;

    let out = run(&server, &apply_args(&fx, "v1.1.0", Some(&hash), true));
    let data = data_of(&out);
    assert_eq!(data["outcome"], "recorded");
    assert_eq!(data["ok"], true);
    assert_eq!(data["record_written"], true);
    assert!(data["run_id"].is_string());
    assert!(
        fx.data
            .join("ign-deploy/capgw/projects/CapApp/release.json")
            .is_file()
    );
    assert_only_gets(&methods(&server).await);
    let dirs = run_dirs(&fx);
    assert_eq!(dirs.len(), 1);
    assert!(
        !dirs[0].join("export").exists(),
        "the project is not replaced, so nothing is saved"
    );
}

// ---------------------------------------------------------------------------
// The unverified verdict (25-12): DPRJ-03, V6, K11.
// ---------------------------------------------------------------------------

/// A gateway that replaces `CapApp` with something other than the artifact
/// (the read-back after the import differs), so the verify cannot pass.
async fn mount_unverifiable(server: &MockServer) {
    mount_deployable(
        server,
        Some(export_zip(CODE_V2, true)),
        export_zip(b"def f():\n    return 3\n", true),
    )
    .await;
}

fn record_path(fx: &Fixture) -> PathBuf {
    fx.data
        .join("ign-deploy/capgw/projects/CapApp/release.json")
}

/// V6, K11, T-25-64, T-25-66: a read-back that differs from the artifact is a
/// success envelope that says so, then exit 6. The live project stays as
/// imported, nothing is restored, no second import is sent and the release
/// record is not replaced.
#[tokio::test]
async fn projects_apply_unverified_exit_6() {
    let fx = fixture();
    git_ignore_runs(&fx);
    put_live_record(&fx, "v1.0.0", CODE_V2);
    let record_before = std::fs::read(record_path(&fx)).expect("record");
    let hash = artifact_hash(&fx);
    let server = MockServer::start().await;
    mount_unverifiable(&server).await;

    let out = run(&server, &apply_args(&fx, "v1.1.0", Some(&hash), true));
    assert_eq!(
        out.status.code(),
        Some(6),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stderr.is_empty(),
        "under --json stderr is empty: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let envelope: Value = serde_json::from_slice(&out.stdout).expect("one envelope");
    assert_eq!(
        envelope["ok"], true,
        "a success envelope, then the exit code"
    );
    let data = &envelope["data"];
    assert_eq!(data["outcome"], "imported_unverified");
    assert_eq!(data["ok"], false);
    assert_eq!(data["slug"], "deploy_project_unverified");
    assert_eq!(data["record_written"], false);
    assert_eq!(data["artifact_sha256"], hash.as_str());
    let run_id = data["run_id"].as_str().expect("run id");
    let run_dir = format!(".ign/deploy/capgw/{run_id}");
    assert_eq!(data["run_dir"], run_dir.as_str());
    assert_eq!(
        data["restore_command"],
        format!(
            "ign project import CapApp --file {run_dir}/export/CapApp.zip --collision-policy overwrite --yes"
        )
        .as_str()
    );

    // The file the command names is the saved pre-image.
    let saved = fx.repo.join(&run_dir).join("export/CapApp.zip");
    assert_eq!(
        std::fs::read(&saved).expect("pre-image"),
        export_zip(CODE_V2, true)
    );

    // result.json holds the same verdict.
    let result: Value = serde_json::from_slice(
        &std::fs::read(fx.repo.join(&run_dir).join("result.json")).expect("result.json"),
    )
    .expect("json");
    assert_eq!(result["outcome"], "imported_unverified");
    assert_eq!(result["ok"], false);
    assert_eq!(result["slug"], "deploy_project_unverified");
    assert_eq!(result["restore_command"], data["restore_command"]);

    // One import, no restore, and the earlier record is untouched.
    let requests = methods(&server).await;
    assert_eq!(
        position(&requests, "POST", "/import/").len(),
        1,
        "no second, unreviewed import: {requests:?}"
    );
    assert_eq!(requests.iter().filter(|(v, _)| v == "POST").count(), 1);
    assert_eq!(
        std::fs::read(record_path(&fx)).expect("record"),
        record_before,
        "no release record is written for an unverified import"
    );
}

/// A project that was created has no pre-image: the verdict still stands and
/// there is no restore command to print.
#[tokio::test]
async fn projects_apply_unverified_create_has_no_restore_command() {
    let fx = fixture();
    git_ignore_runs(&fx);
    let hash = artifact_hash(&fx);
    let server = MockServer::start().await;
    mount_deployable(&server, None, export_zip(b"def f():\n    return 3\n", true)).await;

    let out = run(&server, &apply_args(&fx, "v1.0.0", Some(&hash), true));
    assert_eq!(out.status.code(), Some(6));
    let envelope: Value = serde_json::from_slice(&out.stdout).expect("envelope");
    let data = &envelope["data"];
    assert_eq!(data["outcome"], "imported_unverified");
    assert_eq!(data["ok"], false);
    assert_eq!(data["slug"], "deploy_project_unverified");
    assert!(data["restore_command"].is_null(), "{data}");
    assert!(
        !record_path(&fx).exists(),
        "no record for an unverified create"
    );
}

/// Human mode: the outcome, the hashes, the run directory and the restore
/// command on stdout; one `ign deploy projects:` line per step on stderr.
#[tokio::test]
async fn projects_apply_human_output() {
    let fx = fixture();
    git_ignore_runs(&fx);
    put_live_record(&fx, "v1.0.0", CODE_V2);
    let hash = artifact_hash(&fx);
    let server = MockServer::start().await;
    mount_unverifiable(&server).await;
    let mut args = apply_args(&fx, "v1.1.0", Some(&hash), true);
    args.remove(0); // human mode

    let out = run(&server, &args);
    assert_eq!(out.status.code(), Some(6));
    let stdout = String::from_utf8(out.stdout).expect("utf-8");
    let stderr = String::from_utf8(out.stderr).expect("utf-8");

    assert!(
        stdout.contains("project CapApp on capgw (env dev, release v1.1.0)"),
        "{stdout}"
    );
    assert!(
        stdout.contains("outcome: imported_unverified (NOT verified)"),
        "{stdout}"
    );
    assert!(
        stdout.contains("verdict: deploy_project_unverified"),
        "{stdout}"
    );
    assert!(
        stdout.contains(&format!("artifact sha256 {hash}")),
        "{stdout}"
    );
    assert!(stdout.contains("live sha256     "), "{stdout}");
    assert!(
        stdout.contains("run directory .ign/deploy/capgw/"),
        "{stdout}"
    );
    assert!(
        stdout.contains("ign project import CapApp --file .ign/deploy/capgw/"),
        "{stdout}"
    );
    assert!(
        stdout.contains("/export/CapApp.zip --collision-policy overwrite --yes"),
        "{stdout}"
    );
    assert!(stdout.contains("release record: not written"), "{stdout}");

    // Progress: pre-image, import and verify, each on a prefixed line.
    let lines: Vec<&str> = stderr.lines().collect();
    for needle in ["pre-image saved", "import sent", "verify NOT green"] {
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("ign deploy projects: ") && l.contains(needle)),
            "{needle}: {stderr}"
        );
    }
    // Names and hashes only: the progress never prints file content.
    assert!(!stderr.contains("return 3"), "{stderr}");
    assert!(!stderr.contains("return 2"), "{stderr}");
}

/// A deploy that verifies is human-quiet about verdicts: no slug, no restore
/// line, exit 0.
#[tokio::test]
async fn projects_apply_verified_human_has_no_verdict_lines() {
    let fx = fixture();
    git_ignore_runs(&fx);
    put_live_record(&fx, "v1.0.0", CODE_V2);
    let hash = artifact_hash(&fx);
    let server = MockServer::start().await;
    mount_deployable(
        &server,
        Some(export_zip(CODE_V2, true)),
        export_zip(CODE_V1, true),
    )
    .await;
    let mut args = apply_args(&fx, "v1.1.0", Some(&hash), true);
    args.remove(0);

    let out = run(&server, &args);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).expect("utf-8");
    assert!(stdout.contains("outcome: imported\n"), "{stdout}");
    assert!(!stdout.contains("verdict:"), "{stdout}");
    assert!(!stdout.contains("restore"), "{stdout}");
    let stderr = String::from_utf8(out.stderr).expect("utf-8");
    assert!(
        stderr.contains("ign deploy projects: verify green"),
        "{stderr}"
    );
}

// ---------------------------------------------------------------------------
// The Designer pre-check (25-14): DPRJ-03, K12, T-25-45.
// ---------------------------------------------------------------------------

/// K12 a: an open Designer session refuses a confirmed import before anything
/// is written: no run directory, no pre-image, no POST.
#[tokio::test]
async fn projects_apply_designer_open_refuses() {
    let fx = fixture();
    git_ignore_runs(&fx);
    put_live_record(&fx, "v1.0.0", CODE_V2);
    let hash = artifact_hash(&fx);
    let server = MockServer::start().await;
    mount_deployable(
        &server,
        Some(export_zip(CODE_V2, true)),
        export_zip(CODE_V1, true),
    )
    .await;
    mount_designers(&server, &[("alice", "CapApp", "192.0.2.5:52526")]).await;

    let out = run(&server, &apply_args(&fx, "v1.1.0", Some(&hash), true));
    assert_eq!(
        out.status.code(),
        Some(6),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let err = error_of(&out);
    assert_eq!(err["error"]["code"], "deploy_preflight_failed");
    let message = err["error"]["message"].as_str().expect("message");
    for needle in ["designers", "alice on CapApp from 192.0.2.5:52526"] {
        assert!(message.contains(needle), "{needle}: {message}");
    }
    assert!(run_dirs(&fx).is_empty(), "nothing is written");
    assert!(!fx.repo.join(".ign").exists());
    let requests = methods(&server).await;
    assert!(
        position(&requests, "POST", "/import/").is_empty(),
        "nothing is imported: {requests:?}"
    );
    assert_eq!(requests.iter().filter(|(v, _)| v == "POST").count(), 0);
    let record = std::fs::read_to_string(record_path(&fx)).expect("record");
    assert!(
        record.contains("v1.0.0"),
        "the record is untouched: {record}"
    );
}

/// D-15: `--designers proceed` goes ahead, and the sessions are on record in
/// `run.json` (names only) and in the events.
#[tokio::test]
async fn projects_apply_designers_proceed_records() {
    let fx = fixture();
    git_ignore_runs(&fx);
    put_live_record(&fx, "v1.0.0", CODE_V2);
    let hash = artifact_hash(&fx);
    let server = MockServer::start().await;
    mount_deployable(
        &server,
        Some(export_zip(CODE_V2, true)),
        export_zip(CODE_V1, true),
    )
    .await;
    mount_designers(&server, &[("alice", "CapApp", "192.0.2.5:52526")]).await;

    let mut args = apply_args(&fx, "v1.1.0", Some(&hash), true);
    args.extend(["--designers".to_string(), "proceed".to_string()]);
    let out = run(&server, &args);
    let data = data_of(&out);
    assert_eq!(data["outcome"], "imported");
    let run_id = data["run_id"].as_str().expect("run id");
    let dir = fx.repo.join(".ign/deploy/capgw").join(run_id);
    let run_json: Value =
        serde_json::from_slice(&std::fs::read(dir.join("run.json")).expect("run.json"))
            .expect("run.json is json");
    assert_eq!(run_json["designers"], "proceed");
    assert_eq!(
        run_json["designers_seen"],
        json!([{"user": "alice", "project": "CapApp", "host": "192.0.2.5:52526"}])
    );
    let events = std::fs::read_to_string(dir.join("events.ndjson")).expect("events");
    let proceeded: Vec<Value> = events
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).expect("line"))
        .filter(|l| l["event"] == "designers_proceed")
        .collect();
    assert_eq!(proceeded.len(), 1, "{events}");
    assert_eq!(
        proceeded[0]["sessions"],
        json!([{"user": "alice", "project": "CapApp", "host": "192.0.2.5:52526"}])
    );
}

// ---------------------------------------------------------------------------
// The wrong-target pre-check (25-14): DPRJ-03, T-25-44.
// ---------------------------------------------------------------------------

/// T-25-44: the gateway the profile points at is not the host the target
/// names (the REST name is not the host's `systemName`): refused before
/// anything is written, whatever the project holds.
#[tokio::test]
async fn projects_apply_wrong_target_refuses() {
    let fx = fixture();
    git_ignore_runs(&fx);
    put_live_record(&fx, "v1.0.0", CODE_V2);
    let hash = artifact_hash(&fx);
    let server = MockServer::start().await;
    mount_deployable(
        &server,
        Some(export_zip(CODE_V2, true)),
        export_zip(CODE_V1, true),
    )
    .await;
    mount_gateway_name(&server, "somewhere-else", 1).await;

    let out = run(&server, &apply_args(&fx, "v1.1.0", Some(&hash), true));
    assert_eq!(
        out.status.code(),
        Some(6),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let err = error_of(&out);
    assert_eq!(err["error"]["code"], "deploy_preflight_failed");
    let message = err["error"]["message"].as_str().expect("message");
    for needle in ["wrong_target", "host's systemName"] {
        assert!(message.contains(needle), "{needle}: {message}");
    }
    assert!(
        !message.contains("somewhere-else"),
        "a name the gateway reports is not echoed: {message}"
    );
    assert!(run_dirs(&fx).is_empty(), "nothing is written");
    assert!(!fx.repo.join(".ign").exists());
    let requests = methods(&server).await;
    assert!(
        position(&requests, "POST", "/import/").is_empty(),
        "nothing is imported: {requests:?}"
    );
    assert_eq!(
        position(&requests, "GET", "/designers").len(),
        0,
        "the Designer list is read after the target is proven: {requests:?}"
    );
}

// ---------------------------------------------------------------------------
// The children report (25-15): D-06, K7, T-25-47.
// ---------------------------------------------------------------------------

/// `projects/list` for a parent deploy: `CapApp` itself, the `(name, parent)`
/// projects given, mounted ahead of the plain list [`mount_deployable`]
/// leaves behind.
async fn mount_family(server: &MockServer, family: &[(&str, &str)]) {
    let mut items = vec![json!({"name": "CapApp", "enabled": true})];
    items.extend(
        family
            .iter()
            .map(|(name, parent)| json!({"name": name, "enabled": true, "parent": parent})),
    );
    let total = items.len();
    Mock::given(method("GET"))
        .and(path("/data/api/v1/projects/list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "items": items,
            "metadata": {"total": total, "matching": total, "limit": -1, "offset": 0}
        })))
        .with_priority(1)
        .mount(server)
        .await;
}

/// The export of a child project.
async fn mount_child_export(server: &MockServer, name: &str, zip: Vec<u8>) {
    Mock::given(method("GET"))
        .and(path(format!("/data/api/v1/projects/export/{name}")))
        .respond_with(ResponseTemplate::new(200).set_body_raw(zip, "application/zip"))
        .mount(server)
        .await;
}

/// The release record `ign` left for a child project on the fixture's host.
fn put_child_record(fx: &Fixture, child: &str, release: &str, artifact_sha256: &str) {
    use ignition_core::deploy::projects::ReleaseRecord;
    let record = ReleaseRecord {
        schema_version: 1,
        gateway: "capgw".to_string(),
        project: child.to_string(),
        release: release.to_string(),
        artifact_sha256: artifact_sha256.to_string(),
        run_id: "20261020T101500Z-cd34".to_string(),
        deployed_at: "2026-10-20T10:15:00Z".to_string(),
    };
    put(
        &fx.data,
        &format!("ign-deploy/capgw/projects/{child}/release.json"),
        &record.to_bytes(),
    );
}

/// The canonical sha256 of an export zip.
fn export_sha(zip: &[u8]) -> String {
    ignition_core::deploy::project_artifact::canonical_digest(zip)
        .expect("a project export")
        .sha256
}

/// A parent deploy with `ChildA` (its record equals its export) and `ChildB`
/// (its record differs), a grandchild under `ChildA` and an unrelated
/// project. Returns the fixture, the server, the reviewed hash and the live
/// hash of `ChildA`.
async fn parent_deploy() -> (Fixture, MockServer, String, String) {
    let fx = fixture();
    git_ignore_runs(&fx);
    // The live parent is what the last deploy left, so the only warning a
    // run can carry is about a child.
    put_record_sha(&fx, "v1.0.0", &export_sha(&export_zip(CODE_V2, true)));
    let hash = artifact_hash(&fx);
    let server = MockServer::start().await;
    mount_deployable(
        &server,
        Some(export_zip(CODE_V2, true)),
        export_zip(CODE_V1, true),
    )
    .await;
    mount_family(
        &server,
        &[
            ("ChildA", "CapApp"),
            ("ChildB", "CapApp"),
            ("GrandChild", "ChildA"),
            ("Unrelated", "Elsewhere"),
        ],
    )
    .await;
    let a = export_zip(CODE_V1, true);
    let a_sha = export_sha(&a);
    mount_child_export(&server, "ChildA", a).await;
    mount_child_export(&server, "ChildB", export_zip(CODE_V2, true)).await;
    put_child_record(&fx, "ChildA", "v0.9.0", &a_sha);
    put_child_record(&fx, "ChildB", "v0.8.0", &"b".repeat(64));
    (fx, server, hash, a_sha)
}

/// D-06, K7: after the parent is imported each direct child is compared with
/// the hash its own last deploy recorded. A drifted child is a warning, never
/// a failure; nothing is written to a child.
#[tokio::test]
async fn projects_apply_children_ok_and_mismatch() {
    let (fx, server, hash, a_sha) = parent_deploy().await;

    let out = run(&server, &apply_args(&fx, "v1.1.0", Some(&hash), true));
    let data = data_of(&out);
    assert_eq!(data["outcome"], "imported");
    assert_eq!(data["ok"], true);

    let children = data["children"].as_array().expect("children is a list");
    assert_eq!(children.len(), 2, "direct children only: {children:?}");
    assert_eq!(children[0]["name"], "ChildA");
    assert_eq!(children[0]["status"], "ok");
    assert_eq!(children[0]["release"], "v0.9.0");
    assert_eq!(children[0]["recorded_sha256"], a_sha.as_str());
    assert_eq!(children[0]["live_sha256"], a_sha.as_str());
    assert_eq!(children[1]["name"], "ChildB");
    assert_eq!(children[1]["status"], "mismatch");
    assert_eq!(children[1]["release"], "v0.8.0");
    assert_eq!(children[1]["recorded_sha256"], "b".repeat(64).as_str());
    assert!(is_hex64(&children[1]["live_sha256"]), "{children:?}");
    assert_ne!(children[1]["live_sha256"], children[1]["recorded_sha256"]);

    let warnings: Vec<&str> = data["warnings"]
        .as_array()
        .expect("warnings")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("child project ChildB"), "{warnings:?}");
    assert!(warnings[0].contains("v0.8.0"), "{warnings:?}");

    // Reads only: the one write is the parent's own import.
    let requests = methods(&server).await;
    let writes: Vec<_> = requests.iter().filter(|(v, _)| v != "GET").collect();
    assert_eq!(writes.len(), 1, "{requests:?}");
    assert_eq!(writes[0].1, "/data/api/v1/projects/import/CapApp");
    for (verb, url) in &requests {
        if url.contains("Child") || url.contains("Unrelated") {
            assert_eq!(verb, "GET", "{url}");
            assert!(url.contains("/projects/export/Child"), "{url}");
        }
    }
    assert!(
        !requests.iter().any(|(_, url)| url.contains("GrandChild")),
        "a grandchild is not swept: {requests:?}"
    );
}

/// The human form lists every child with its status, and the mismatch is a
/// warning line.
#[tokio::test]
async fn projects_apply_children_human() {
    let (fx, server, hash, _) = parent_deploy().await;
    let mut args = apply_args(&fx, "v1.1.0", Some(&hash), true);
    args.remove(0); // human mode

    let out = run(&server, &args);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).expect("utf-8");
    assert!(stdout.contains("\nchildren:\n"), "{stdout}");
    assert!(stdout.contains("\n  ChildA: ok (v0.9.0)\n"), "{stdout}");
    assert!(
        stdout.contains("\n  ChildB: MISMATCH (v0.8.0)\n"),
        "{stdout}"
    );
    assert!(stdout.contains("warning: child project ChildB"), "{stdout}");
    let stderr = String::from_utf8(out.stderr).expect("utf-8");
    assert!(
        stderr.contains("ign deploy projects: child ChildB: MISMATCH"),
        "{stderr}"
    );
}

// ============================================================================
// 25-17: the secret canary (SC-5, DSURF-03, DPRJ-03)
// ============================================================================

use ignition_core::actions::deploy_projects::PROJECTS_CANARY_EXEMPT;

/// Scripts can embed credentials. This string is placed in a project resource
/// of the checkout and in the live project the gateway exports; the only
/// file allowed to hold it afterwards is the pre-image export, named by
/// [`PROJECTS_CANARY_EXEMPT`].
const CANARY_PROJECT: &str = "CANARY-PROJECT-25";
/// The checkout's script.
const CANARY_CHECKOUT: &[u8] = b"PASSWORD = 'CANARY-PROJECT-25'\n";
/// The live project's script: the canary, and a line the checkout lacks.
const CANARY_LIVE: &[u8] = b"PASSWORD = 'CANARY-PROJECT-25'\nOLD = 1\n";
/// A read-back that is not the checkout.
const CANARY_BAD: &[u8] = b"PASSWORD = 'CANARY-PROJECT-25'\nOTHER = 3\n";

/// [`fixture`] whose script carries the canary.
fn canary_fixture() -> Fixture {
    let fx = fixture();
    put(
        &fx.repo,
        "ignition/script-python/cap/code.py",
        CANARY_CHECKOUT,
    );
    fx
}

/// Whether `rel` (below a run directory) is named by
/// [`PROJECTS_CANARY_EXEMPT`]: a bare name matches the top-level entry and
/// everything below it.
fn is_canary_exempt(rel: &Path) -> bool {
    let first = rel
        .components()
        .next()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .unwrap_or_default();
    PROJECTS_CANARY_EXEMPT.contains(&first.as_str())
}

/// Every file below `dir`, relative to it, sorted.
fn files_below(dir: &Path) -> Vec<PathBuf> {
    fn walk(root: &Path, dir: &Path, found: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("read_dir") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                walk(root, &path, found);
            } else {
                found.push(path.strip_prefix(root).expect("below root").to_path_buf());
            }
        }
    }
    let mut found = Vec::new();
    walk(dir, dir, &mut found);
    found.sort();
    found
}

fn holds_canary(bytes: &[u8]) -> bool {
    bytes
        .windows(CANARY_PROJECT.len())
        .any(|w| w == CANARY_PROJECT.as_bytes())
}

/// Whether any member of the zip `bytes` holds the canary. The members are
/// deflated, so the canary is not a literal run of bytes in the archive.
fn zip_holds_canary(bytes: &[u8]) -> bool {
    use std::io::Read as _;
    let Ok(mut archive) = zip::ZipArchive::new(std::io::Cursor::new(bytes)) else {
        return false;
    };
    (0..archive.len()).any(|i| {
        let mut member = Vec::new();
        archive
            .by_index(i)
            .expect("member")
            .read_to_end(&mut member)
            .expect("read member");
        holds_canary(&member)
    })
}

/// The files below `dir` that hold the canary, leaving out the entries
/// [`PROJECTS_CANARY_EXEMPT`] names when `honour_exempt`.
fn canary_files(dir: &Path, honour_exempt: bool) -> Vec<PathBuf> {
    files_below(dir)
        .into_iter()
        .filter(|rel| !(honour_exempt && is_canary_exempt(rel)))
        .filter(|rel| {
            let bytes = std::fs::read(dir.join(rel)).expect("read file");
            holds_canary(&bytes) || zip_holds_canary(&bytes)
        })
        .collect()
}

/// The canary is on neither stream.
fn assert_streams_canary_free(out: &std::process::Output, what: &str) {
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains(CANARY_PROJECT),
        "canary on stdout: {what}"
    );
    assert!(
        !String::from_utf8_lossy(&out.stderr).contains(CANARY_PROJECT),
        "canary on stderr: {what}"
    );
}

/// The canary is in no scanned file of any run directory, and not in the
/// release record directory. The scan is never vacuous: each run directory
/// must hold the four audit files and the walk must have found them.
/// Returns the run directories scanned.
fn assert_run_files_canary_free(fx: &Fixture, what: &str) -> Vec<PathBuf> {
    let dirs = run_dirs(fx);
    for dir in &dirs {
        let walked = files_below(dir);
        for file in ["run.json", "plan.json", "events.ndjson", "result.json"] {
            assert!(
                walked.iter().any(|rel| rel == Path::new(file)),
                "{file} was scanned in {dir:?}: {what}"
            );
        }
        let leaks = canary_files(dir, true);
        assert!(leaks.is_empty(), "canary in {leaks:?} of {dir:?}: {what}");
    }
    let records = fx.data.join("ign-deploy");
    if records.exists() {
        let leaks = canary_files(&records, false);
        assert!(leaks.is_empty(), "canary in the record {leaks:?}: {what}");
    }
    dirs
}

/// The one exempt file exists, holds the canary, is owner-only inside owner
/// -only directories, is the only exempt file, and git ignores it.
fn assert_exempt_pre_image(fx: &Fixture, run_dir: &Path) {
    let exempt: Vec<PathBuf> = files_below(run_dir)
        .into_iter()
        .filter(|rel| is_canary_exempt(rel))
        .collect();
    assert_eq!(
        exempt,
        [PathBuf::from("export/CapApp.zip")],
        "the pre-image is the only exempt file"
    );
    let pre = run_dir.join("export/CapApp.zip");
    assert!(
        zip_holds_canary(&std::fs::read(&pre).expect("pre-image")),
        "the exempt file holds the canary (the exemption is not vacuous)"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).expect("stat").permissions().mode() & 0o777;
        assert_eq!(mode(&pre), 0o600, "the pre-image is 0600");
        assert_eq!(mode(&run_dir.join("export")), 0o700);
        assert_eq!(mode(run_dir), 0o700, "inside a 0700 run directory");
    }
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(&fx.repo)
        .args(["check-ignore", "-q", "--"])
        .arg(&pre)
        .status()
        .expect("git check-ignore");
    assert_eq!(status.code(), Some(0), "git ignores the pre-image");
}

/// A confirmed import of a project whose checkout and live copy both carry
/// the canary, in `--json` or human mode.
async fn canary_apply(human: bool) {
    let what = if human { "apply, human" } else { "apply, json" };
    let fx = canary_fixture();
    git_ignore_runs(&fx);
    put_live_record(&fx, "v1.0.0", CANARY_LIVE);
    let hash = artifact_hash(&fx);
    let server = MockServer::start().await;
    mount_deployable(
        &server,
        Some(export_zip(CANARY_LIVE, true)),
        export_zip(CANARY_CHECKOUT, true),
    )
    .await;
    let mut args = apply_args(&fx, "v1.1.0", Some(&hash), true);
    if human {
        args.remove(0);
    }

    let out = run(&server, &args);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{what}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // The import really ran, so the canary-bearing export really was read.
    let imports = position(&methods(&server).await, "POST", "/import/");
    assert_eq!(imports.len(), 1, "{what}");
    assert_streams_canary_free(&out, what);
    let dirs = assert_run_files_canary_free(&fx, what);
    assert_eq!(dirs.len(), 1, "{what}");
    assert_exempt_pre_image(&fx, &dirs[0]);
    // The release record exists (so the scan of it is not vacuous).
    let record = std::fs::read_to_string(record_path(&fx)).expect("record");
    assert!(record.contains("v1.1.0"), "{what}: {record}");
}

/// SC-5, DSURF-03, DPRJ-03: a confirmed import never lets project content
/// reach stdout, stderr, a run file or the release record; only the pre-image
/// holds it.
#[tokio::test]
async fn projects_canary_apply_json_and_human() {
    canary_apply(false).await;
    canary_apply(true).await;
}

/// A deploy whose read-back differs from the checkout, in `--json` or human
/// mode: the verdict path prints names and hashes only.
async fn canary_unverified(human: bool) {
    let what = if human {
        "unverified, human"
    } else {
        "unverified, json"
    };
    let fx = canary_fixture();
    git_ignore_runs(&fx);
    put_live_record(&fx, "v1.0.0", CANARY_LIVE);
    let record_before = std::fs::read(record_path(&fx)).expect("record");
    let hash = artifact_hash(&fx);
    let server = MockServer::start().await;
    mount_deployable(
        &server,
        Some(export_zip(CANARY_LIVE, true)),
        export_zip(CANARY_BAD, true),
    )
    .await;
    let mut args = apply_args(&fx, "v1.1.0", Some(&hash), true);
    if human {
        args.remove(0);
    }

    let out = run(&server, &args);
    assert_eq!(
        out.status.code(),
        Some(6),
        "{what}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("imported_unverified"),
        "{what}: the verdict path ran"
    );
    assert_streams_canary_free(&out, what);
    let dirs = assert_run_files_canary_free(&fx, what);
    assert_eq!(dirs.len(), 1, "{what}");
    assert_exempt_pre_image(&fx, &dirs[0]);
    assert_eq!(
        std::fs::read(record_path(&fx)).expect("record"),
        record_before,
        "{what}: no record for an unverified import"
    );
}

/// `--check` over a canary-bearing live project, and an `imported_unverified`
/// verdict, in both output modes.
#[tokio::test]
async fn projects_canary_check_and_verdict() {
    for human in [false, true] {
        let what = if human { "check, human" } else { "check, json" };
        let fx = canary_fixture();
        git_ignore_runs(&fx);
        put_live_record(&fx, "v1.0.0", CANARY_LIVE);
        let server = MockServer::start().await;
        mount_list(&server, &["CapApp"]).await;
        mount_find_found(&server).await;
        mount_export(&server, export_zip(CANARY_LIVE, true)).await;
        let mut args = args_with(&fx, "v1.1.0", &[]);
        if human {
            args.remove(0);
        }

        let out = run(&server, &args);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{what}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        // The live export was read and compared (the check is not vacuous).
        let requests = methods(&server).await;
        assert!(
            !position(&requests, "GET", "/export/").is_empty(),
            "{what}: {requests:?}"
        );
        if !human {
            let envelope: Value = serde_json::from_slice(&out.stdout).expect("envelope");
            assert_eq!(envelope["data"]["action"], "import", "{what}");
        }
        assert_streams_canary_free(&out, what);
        assert!(
            !fx.repo.join(".ign").exists(),
            "{what}: a check writes no run"
        );
        assert!(assert_run_files_canary_free(&fx, what).is_empty());
    }
    canary_unverified(false).await;
    canary_unverified(true).await;
}

/// The export answers `first` once and `later` from then on: a project that
/// another administrator edits between the plan and the pre-image.
struct ExportMoves {
    calls: Arc<std::sync::atomic::AtomicUsize>,
    first: Vec<u8>,
    later: Vec<u8>,
}

impl Respond for ExportMoves {
    fn respond(&self, _request: &Request) -> ResponseTemplate {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        let zip = if n == 0 { &self.first } else { &self.later };
        ResponseTemplate::new(200)
            .set_body_raw(zip.clone(), "application/zip")
            .insert_header(
                "Content-Disposition",
                "attachment; filename=\"CapApp-export.zip\"",
            )
    }
}

/// A refused run: exit 6, one error envelope on stderr with `code`, nothing
/// on stdout, and the canary on neither stream nor in the message.
fn assert_canary_refusal(out: &std::process::Output, code: &str) {
    assert_eq!(
        out.status.code(),
        Some(6),
        "{code}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let err = error_of(out);
    assert_eq!(err["error"]["code"], code);
    assert_streams_canary_free(out, code);
}

/// SC-5, DSURF-03: every refusal of a confirmed run says nothing of the
/// project, and leaves nothing but the exempt pre-image behind. The checkout
/// and the live export both hold the canary throughout.
#[tokio::test]
async fn projects_canary_refusals() {
    // project_hash_mismatch: refused before any request, no run directory.
    {
        let fx = canary_fixture();
        git_ignore_runs(&fx);
        put_live_record(&fx, "v1.0.0", CANARY_LIVE);
        let server = MockServer::start().await;
        mount_deployable(
            &server,
            Some(export_zip(CANARY_LIVE, true)),
            export_zip(CANARY_CHECKOUT, true),
        )
        .await;
        let zeros = "0".repeat(64);
        let out = run(&server, &apply_args(&fx, "v1.1.0", Some(&zeros), true));
        assert_canary_refusal(&out, "project_hash_mismatch");
        assert!(methods(&server).await.is_empty(), "no request was sent");
        assert!(!fx.repo.join(".ign").exists(), "no run directory");
    }

    // deploy_preflight_failed, designers: refused before the run directory.
    {
        let fx = canary_fixture();
        git_ignore_runs(&fx);
        put_live_record(&fx, "v1.0.0", CANARY_LIVE);
        let hash = artifact_hash(&fx);
        let server = MockServer::start().await;
        mount_deployable(
            &server,
            Some(export_zip(CANARY_LIVE, true)),
            export_zip(CANARY_CHECKOUT, true),
        )
        .await;
        mount_designers(&server, &[("alice", "CapApp", "192.0.2.5:52526")]).await;
        let out = run(&server, &apply_args(&fx, "v1.1.0", Some(&hash), true));
        assert_canary_refusal(&out, "deploy_preflight_failed");
        let requests = methods(&server).await;
        assert!(!position(&requests, "GET", "/export/").is_empty());
        assert!(position(&requests, "POST", "/import/").is_empty());
        assert!(!fx.repo.join(".ign").exists(), "no run directory");
    }

    // deploy_preflight_failed, wrong target.
    {
        let fx = canary_fixture();
        git_ignore_runs(&fx);
        put_live_record(&fx, "v1.0.0", CANARY_LIVE);
        let hash = artifact_hash(&fx);
        let server = MockServer::start().await;
        mount_deployable(
            &server,
            Some(export_zip(CANARY_LIVE, true)),
            export_zip(CANARY_CHECKOUT, true),
        )
        .await;
        mount_gateway_name(&server, "somewhere-else", 1).await;
        let out = run(&server, &apply_args(&fx, "v1.1.0", Some(&hash), true));
        assert_canary_refusal(&out, "deploy_preflight_failed");
        let requests = methods(&server).await;
        assert!(!position(&requests, "GET", "/export/").is_empty());
        assert!(position(&requests, "POST", "/import/").is_empty());
        assert!(!fx.repo.join(".ign").exists(), "no run directory");
    }

    // plan_stale: the live project moves between the plan and the pre-image.
    {
        let fx = canary_fixture();
        git_ignore_runs(&fx);
        put_live_record(&fx, "v1.0.0", CANARY_LIVE);
        let hash = artifact_hash(&fx);
        let record_before = std::fs::read(record_path(&fx)).expect("record");
        let server = MockServer::start().await;
        mount_deployable(
            &server,
            Some(export_zip(CANARY_LIVE, true)),
            export_zip(CANARY_CHECKOUT, true),
        )
        .await;
        // Ahead of the plain export of `mount_deployable`.
        Mock::given(method("GET"))
            .and(path("/data/api/v1/projects/export/CapApp"))
            .respond_with(ExportMoves {
                calls: Arc::default(),
                first: export_zip(CANARY_LIVE, true),
                later: export_zip(CANARY_BAD, true),
            })
            .with_priority(1)
            .mount(&server)
            .await;
        let out = run(&server, &apply_args(&fx, "v1.1.0", Some(&hash), true));
        assert_canary_refusal(&out, "plan_stale");
        let requests = methods(&server).await;
        assert!(
            position(&requests, "POST", "/import/").is_empty(),
            "nothing is imported: {requests:?}"
        );
        let dirs = assert_run_files_canary_free(&fx, "plan_stale");
        assert_eq!(dirs.len(), 1, "plan_stale");
        assert_exempt_pre_image(&fx, &dirs[0]);
        let result: Value = serde_json::from_slice(
            &std::fs::read(dirs[0].join("result.json")).expect("result.json"),
        )
        .expect("result.json is json");
        assert_eq!(result["slug"], "plan_stale");
        assert_eq!(
            std::fs::read(record_path(&fx)).expect("record"),
            record_before,
            "no record for a stale run"
        );
    }

    // import_denied: the gateway refuses the import over a 200 answer.
    {
        let fx = canary_fixture();
        git_ignore_runs(&fx);
        put_live_record(&fx, "v1.0.0", CANARY_LIVE);
        let hash = artifact_hash(&fx);
        let record_before = std::fs::read(record_path(&fx)).expect("record");
        let server = MockServer::start().await;
        mount_deployable(
            &server,
            Some(export_zip(CANARY_LIVE, true)),
            export_zip(CANARY_CHECKOUT, true),
        )
        .await;
        Mock::given(method("POST"))
            .and(path("/data/api/v1/projects/import/CapApp"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "success": false,
                "problem": "the gateway refused the import"
            })))
            .with_priority(1)
            .mount(&server)
            .await;
        let out = run(&server, &apply_args(&fx, "v1.1.0", Some(&hash), true));
        assert_canary_refusal(&out, "import_denied");
        let requests = methods(&server).await;
        assert_eq!(
            position(&requests, "POST", "/import/").len(),
            1,
            "the import was sent: {requests:?}"
        );
        let dirs = assert_run_files_canary_free(&fx, "import_denied");
        assert_eq!(dirs.len(), 1, "import_denied");
        assert_exempt_pre_image(&fx, &dirs[0]);
        let result: Value = serde_json::from_slice(
            &std::fs::read(dirs[0].join("result.json")).expect("result.json"),
        )
        .expect("result.json is json");
        assert_eq!(result["slug"], "import_denied");
        assert_eq!(
            std::fs::read(record_path(&fx)).expect("record"),
            record_before,
            "no record for a denied import"
        );
    }
}

// ---- Tags the project uses (quick task 261106-bt0) --------------------------

/// A script that reads a tag of a provider the gateway does not list.
fn add_script_reading_ghost_provider(fx: &Fixture) {
    put(
        &fx.repo,
        "ignition/script-python/ghost/resource.json",
        br#"{"scope":"A","version":1,"files":["code.py"],"attributes":{}}"#,
    );
    put(
        &fx.repo,
        "ignition/script-python/ghost/code.py",
        b"TAGS = [\"[ghost]Area/Remote\"]\n",
    );
}

/// The provider `default` holding `Area/Present` only.
async fn mount_default_with_present_only(server: &MockServer) {
    mount_tag_providers(server, &["default"]).await;
    mount_tag_export(
        server,
        "default",
        json!({
            "name": "",
            "tagType": "Provider",
            "tags": [{
                "name": "Area",
                "tagType": "Folder",
                "tags": [{"name": "Present", "tagType": "AtomicTag"}]
            }]
        }),
    )
    .await;
}

fn tag_export_requests(requests: &[(String, String)]) -> usize {
    requests
        .iter()
        .filter(|(_, url)| url.ends_with("/tags/export"))
        .count()
}

/// R5: the approver sees the missing paths and the unknown provider in the
/// confirmation refusal, before the import, and the slug does not move.
#[tokio::test]
async fn projects_apply_refusal_names_the_missing_tags() {
    let fx = fixture();
    add_timer_reading_tags(&fx);
    add_script_reading_ghost_provider(&fx);
    git_ignore_runs(&fx);
    let hash = artifact_hash(&fx);
    let server = MockServer::start().await;
    mount_list(&server, &[]).await;
    mount_find_missing(&server).await;
    mount_default_with_present_only(&server).await;

    let out = run(&server, &apply_args(&fx, "v1.0.0", Some(&hash), false));
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let err = error_of(&out);
    assert_eq!(err["error"]["code"], "confirmation_required");
    let message = err["error"]["message"].as_str().expect("message");
    for needle in ["[default]Area/Absent", "ghost"] {
        assert!(message.contains(needle), "{needle}: {message}");
    }
    assert!(
        !message.contains("[default]Area/Present"),
        "a tag the gateway has is not named: {message}"
    );
    assert_only_gets(&methods(&server).await);
}

/// The approver sees that a file was read only in part, and which one.
#[tokio::test]
async fn projects_apply_refusal_names_a_file_over_the_read_limit() {
    let fx = fixture();
    add_script_over_the_read_limit(&fx);
    git_ignore_runs(&fx);
    let hash = artifact_hash(&fx);
    let server = MockServer::start().await;
    mount_list(&server, &[]).await;
    mount_find_missing(&server).await;

    let out = run(&server, &apply_args(&fx, "v1.0.0", Some(&hash), false));
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let err = error_of(&out);
    assert_eq!(err["error"]["code"], "confirmation_required");
    let message = err["error"]["message"].as_str().expect("message");
    for needle in ["NOT CHECKED", "ignition/script-python/big/code.py"] {
        assert!(message.contains(needle), "{needle}: {message}");
    }
    assert_only_gets(&methods(&server).await);
}

/// R6: a refused export is a warning, never a failure, and the output says it
/// did not look.
#[tokio::test]
async fn projects_check_missing_tags_export_refused_exits_zero_and_says_not_checked() {
    let fx = fixture();
    add_timer_reading_tags(&fx);
    let server = MockServer::start().await;
    mount_list(&server, &[]).await;
    mount_find_missing(&server).await;
    mount_tag_providers(&server, &["default"]).await;
    Mock::given(method("GET"))
        .and(path("/data/api/v1/tags/export"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&server)
        .await;

    let data = data_of(&run(&server, &check_args(&fx, "dev")));
    assert_eq!(data["action"], "create");
    assert!(data["missing_tags"].is_null(), "{data}");
    assert!(data["missing_tags_count"].is_null(), "{data}");
    let unavailable = data["missing_tags_unavailable"]
        .as_array()
        .expect("unavailable");
    assert_eq!(unavailable.len(), 1, "{data}");
    assert_eq!(unavailable[0]["provider"], "default");
    let reason = unavailable[0]["reason"].as_str().expect("reason");
    assert!(reason.contains("auth_rejected"), "{reason}");

    let out = run(&server, &human_args(&fx));
    assert_eq!(out.status.code(), Some(0));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("NOT CHECKED"), "{text}");
    assert!(!text.contains("no missing"), "{text}");
}

/// A `Provider` root with no `tags` key is not what a gateway writes for an
/// empty provider: the check says it did not look and does not say "missing".
#[tokio::test]
async fn projects_check_a_provider_root_with_no_tags_says_not_checked() {
    let fx = fixture();
    add_timer_reading_tags(&fx);
    let server = MockServer::start().await;
    mount_list(&server, &[]).await;
    mount_find_missing(&server).await;
    mount_tag_providers(&server, &["default"]).await;
    mount_tag_export(
        &server,
        "default",
        json!({"name": "", "tagType": "Provider"}),
    )
    .await;

    let out = run(&server, &human_args(&fx));
    assert_eq!(out.status.code(), Some(0));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("tags: NOT CHECKED (default): the provider's tag export is not a tag tree"),
        "{text}"
    );
    assert!(!text.contains("no missing"), "{text}");
}

/// The provider `default` whose `Area` is a UDT instance of a type the export
/// does not hold, so no path below it can be resolved.
async fn mount_default_with_an_unresolved_udt(server: &MockServer) {
    mount_tag_providers(server, &["default"]).await;
    mount_tag_export(
        server,
        "default",
        json!({
            "name": "",
            "tagType": "Provider",
            "tags": [{
                "name": "Area",
                "tagType": "UdtInstance",
                "typeId": "No/Such",
                "tags": []
            }]
        }),
    )
    .await;
}

/// A path through a UDT type the export does not resolve is neither missing
/// nor clean: JSON, the human `tags:` block and the confirmation refusal all
/// say it was not checked, and the exit codes do not move.
#[tokio::test]
async fn projects_check_an_unresolved_udt_type_says_not_checked() {
    let fx = fixture();
    add_timer_reading_tags(&fx);
    let server = MockServer::start().await;
    mount_list(&server, &[]).await;
    mount_find_missing(&server).await;
    mount_default_with_an_unresolved_udt(&server).await;

    let data = data_of(&run(&server, &check_args(&fx, "dev")));
    assert!(data["missing_tags"].is_null(), "{data}");
    assert!(data["missing_tags_count"].is_null(), "{data}");
    let unavailable = data["missing_tags_unavailable"]
        .as_array()
        .expect("unavailable");
    assert_eq!(unavailable.len(), 1, "{data}");
    assert_eq!(unavailable[0]["provider"], "default", "{data}");
    let reason = unavailable[0]["reason"].as_str().expect("reason");
    assert!(
        reason.contains("[default]Area/Absent, [default]Area/Present"),
        "{reason}"
    );

    let out = run(&server, &human_args(&fx));
    assert_eq!(out.status.code(), Some(0));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains(
            "tags: NOT CHECKED (default): the provider's tag export does not resolve the UDT type of 2 tag path(s)"
        ),
        "{text}"
    );
    assert!(!text.contains("no missing"), "{text}");

    let fx = fixture();
    add_timer_reading_tags(&fx);
    git_ignore_runs(&fx);
    let hash = artifact_hash(&fx);
    let server = MockServer::start().await;
    mount_list(&server, &[]).await;
    mount_find_missing(&server).await;
    mount_default_with_an_unresolved_udt(&server).await;

    let out = run(&server, &apply_args(&fx, "v1.0.0", Some(&hash), false));
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let err = error_of(&out);
    assert_eq!(err["error"]["code"], "confirmation_required");
    let message = err["error"]["message"].as_str().expect("message");
    assert!(
        message.contains("tags NOT CHECKED for default"),
        "{message}"
    );
    assert_only_gets(&methods(&server).await);
}

/// A file over the read limit is scanned in part: the check says so and names
/// the file, in JSON and in the human output, and the exit code stays 0.
#[tokio::test]
async fn projects_check_a_file_over_the_read_limit_is_not_clean() {
    let fx = fixture();
    add_script_over_the_read_limit(&fx);
    let server = MockServer::start().await;
    mount_list(&server, &[]).await;
    mount_find_missing(&server).await;

    let data = data_of(&run(&server, &check_args(&fx, "dev")));
    assert!(data["missing_tags"].is_null(), "{data}");
    assert!(data["missing_tags_count"].is_null(), "{data}");
    let unavailable = data["missing_tags_unavailable"]
        .as_array()
        .expect("unavailable");
    assert_eq!(unavailable.len(), 1, "{data}");
    assert!(unavailable[0]["provider"].is_null(), "{data}");
    let reason = unavailable[0]["reason"].as_str().expect("reason");
    assert!(
        reason.contains("ignition/script-python/big/code.py"),
        "{reason}"
    );

    let out = run(&server, &human_args(&fx));
    assert_eq!(out.status.code(), Some(0));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains(
            "tags: NOT CHECKED (every provider): the part past the 16 MiB read limit of 1 project file(s): ignition/script-python/big/code.py"
        ),
        "{text}"
    );
    assert!(!text.contains("no missing"), "{text}");
}

/// A package directory name with a newline, an escape and a bidi override. A
/// Windows file system can't hold it, so the tests that use it are unix only.
#[cfg(unix)]
const FAKING_DIR: &str = "a\nartifact_sha256 fake\u{1b}[2K\u{202e}z";

/// [`FAKING_DIR`] as the output must show it: written out with escapes.
#[cfg(unix)]
const FAKING_DIR_WRITTEN: &str = "a\\nartifact_sha256 fake\\u{1b}[2K\\u{202e}z";

/// A member name must not be able to add a line to the confirmation prose: the
/// one `artifact_sha256 ` line is the last, and it holds the real hash.
#[cfg(unix)]
#[tokio::test]
async fn projects_apply_refusal_a_file_name_cannot_fake_a_line() {
    let fx = fixture();
    add_script_over_the_read_limit_in(&fx, FAKING_DIR);
    git_ignore_runs(&fx);
    let hash = artifact_hash(&fx);
    let server = MockServer::start().await;
    mount_list(&server, &[]).await;
    mount_find_missing(&server).await;

    let out = run(&server, &apply_args(&fx, "v1.0.0", Some(&hash), false));
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let err = error_of(&out);
    assert_eq!(err["error"]["code"], "confirmation_required");
    let message = err["error"]["message"].as_str().expect("message");
    assert_one_hash_line(message, &hash);
    let not_checked: Vec<&str> = message
        .lines()
        .filter(|line| line.starts_with("tags NOT CHECKED"))
        .collect();
    assert_eq!(not_checked.len(), 1, "{message}");
    assert!(not_checked[0].contains(FAKING_DIR_WRITTEN), "{message}");
    assert!(!message.contains('\u{1b}'), "{message:?}");
    assert!(!message.contains('\u{202e}'), "{message:?}");

    let mut args = apply_args(&fx, "v1.0.0", Some(&hash), false);
    args.retain(|a| a != "--json");
    let out = run(&server, &args);
    assert_eq!(out.status.code(), Some(2));
    let text = String::from_utf8_lossy(&out.stderr);
    assert_one_hash_line(&text, &hash);
    assert!(text.contains(FAKING_DIR_WRITTEN), "{text}");
    assert!(!text.contains('\u{1b}'), "{text:?}");
    assert!(!text.contains('\u{202e}'), "{text:?}");
    assert_only_gets(&methods(&server).await);
}

/// Exactly one line of `text` starts `artifact_sha256 `, and it names `hash`.
#[cfg(unix)]
fn assert_one_hash_line(text: &str, hash: &str) {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim_start)
        .filter(|line| line.starts_with("artifact_sha256 "))
        .collect();
    assert_eq!(lines.len(), 1, "{text}");
    assert!(lines[0].contains(hash), "{text}");
}

/// The same file name through every output of a check: the JSON reason, the
/// warnings and the human `tags:` block.
#[cfg(unix)]
#[tokio::test]
async fn projects_check_a_file_name_is_written_out_in_every_output() {
    let fx = fixture();
    add_script_over_the_read_limit_in(&fx, FAKING_DIR);
    let server = MockServer::start().await;
    mount_list(&server, &[]).await;
    mount_find_missing(&server).await;

    let data = data_of(&run(&server, &check_args(&fx, "dev")));
    let unavailable = data["missing_tags_unavailable"]
        .as_array()
        .expect("unavailable");
    assert_eq!(unavailable.len(), 1, "{data}");
    let reason = unavailable[0]["reason"].as_str().expect("reason");
    assert!(reason.contains(FAKING_DIR_WRITTEN), "{reason:?}");
    assert!(!reason.contains('\n'), "{reason:?}");
    for warning in data["warnings"].as_array().expect("warnings") {
        let warning = warning.as_str().expect("a warning is text");
        for bad in ['\n', '\u{1b}', '\u{202e}'] {
            assert!(!warning.contains(bad), "{warning:?}");
        }
    }

    let out = run(&server, &human_args(&fx));
    assert_eq!(out.status.code(), Some(0));
    let text = String::from_utf8_lossy(&out.stdout);
    let block: Vec<&str> = text
        .lines()
        .filter(|line| line.starts_with("tags: NOT CHECKED"))
        .collect();
    assert_eq!(block.len(), 1, "{text}");
    assert!(block[0].contains(FAKING_DIR_WRITTEN), "{text}");
    assert!(!text.contains('\u{1b}'), "{text:?}");
    assert!(!text.contains('\u{202e}'), "{text:?}");
}

/// The `files` of a missing tag: a bidi override in the directory name is
/// written out in JSON and never reaches the terminal raw.
#[cfg(unix)]
#[tokio::test]
async fn projects_check_a_file_name_is_written_out_in_files() {
    let fx = fixture();
    put(
        &fx.repo,
        "ignition/script-python/a\u{202e}b/resource.json",
        br#"{"scope":"A","version":1,"files":["code.py"],"attributes":{}}"#,
    );
    put(
        &fx.repo,
        "ignition/script-python/a\u{202e}b/code.py",
        b"TAGS = [\"[default]Area/Absent\"]\n",
    );
    let server = MockServer::start().await;
    mount_list(&server, &[]).await;
    mount_find_missing(&server).await;
    mount_tag_providers(&server, &["default"]).await;
    mount_tag_export(
        &server,
        "default",
        json!({"name": "", "tagType": "Provider", "tags": []}),
    )
    .await;

    let data = data_of(&run(&server, &check_args(&fx, "dev")));
    let file = data["missing_tags"][0]["files"][0]
        .as_str()
        .expect("a file name");
    assert_eq!(file, "ignition/script-python/a\\u{202e}b/code.py", "{data}");

    let out = run(&server, &human_args(&fx));
    assert_eq!(out.status.code(), Some(0));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("[default]Area/Absent"), "{text}");
    assert!(!text.contains('\u{202e}'), "{text:?}");
}

fn human_args(fx: &Fixture) -> Vec<String> {
    let mut args = check_args(fx, "dev");
    args.retain(|a| a != "--json");
    args
}

/// R7: a reference to a provider the target lacks is never clean, costs no
/// export, and changes neither the exit code nor the plan.
#[tokio::test]
async fn projects_check_missing_tags_unknown_provider_is_reported_and_costs_no_export() {
    let fx = fixture();
    add_script_reading_ghost_provider(&fx);
    let server = MockServer::start().await;
    mount_list(&server, &[]).await;
    mount_find_missing(&server).await;
    mount_default_with_present_only(&server).await;

    let data = data_of(&run(&server, &check_args(&fx, "dev")));
    assert_eq!(data["missing_tags"], json!([]));
    assert_eq!(
        data["missing_tags_unknown_providers"],
        json!([{
            "provider": "ghost",
            "path_count": 1,
            "files": ["ignition/script-python/ghost/code.py"]
        }])
    );
    assert_eq!(data["missing_tags_unknown_providers_count"], 1);
    assert!(data["missing_tags_unavailable"].is_null(), "{data}");
    let warnings = data["warnings"].as_array().expect("warnings");
    assert!(
        warnings
            .iter()
            .any(|w| w.as_str().is_some_and(|w| w.contains("ghost"))),
        "{warnings:?}"
    );
    assert_eq!(tag_export_requests(&methods(&server).await), 0);

    let out = run(&server, &human_args(&fx));
    assert_eq!(out.status.code(), Some(0));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("ghost"), "{text}");
    assert!(text.contains("warning: "), "{text}");
    assert!(!text.contains("no missing"), "{text}");
    assert_eq!(tag_export_requests(&methods(&server).await), 0);
}

/// `deploy projects --rollback-run <RUN_ID>` (26-12) with the fixture's
/// repo and targets, plus `extra`.
fn rollback_args(fx: &Fixture, run_id: &str, extra: &[&str]) -> Vec<String> {
    let mut args: Vec<String> = [
        "--json",
        "deploy",
        "projects",
        "--env",
        "dev",
        "--rollback-run",
        run_id,
        "--repo",
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect();
    args.push(fx.repo.display().to_string());
    args.push("--targets".into());
    args.push(fx.targets.display().to_string());
    args.extend(extra.iter().map(|s| (*s).to_string()));
    args
}

/// 26-12: the flag's shape. `--help` lists it; `--release` is required
/// without it and refused beside it, as are the reviewed hashes; a project
/// that owns no provider has no run to undo. Nothing is contacted.
#[tokio::test]
async fn projects_rollback_run_flag_shape() {
    let fx = fixture();
    let server = MockServer::start().await;

    let help = run(
        &server,
        &["deploy".into(), "projects".into(), "--help".into()],
    );
    assert_eq!(help.status.code(), Some(0));
    let text = String::from_utf8_lossy(&help.stdout);
    assert!(text.contains("--rollback-run <RUN_ID>"), "{text}");
    // 26-13: the backup wait of a pair.
    assert!(text.contains("--backup-timeout <SECS>"), "{text}");
    assert!(text.contains("[default: 300]"), "{text}");

    let mut no_release = check_args(&fx, "dev");
    let at = no_release
        .iter()
        .position(|a| a == "--release")
        .expect("flag");
    no_release.drain(at..at + 2);
    assert_eq!(run(&server, &no_release).status.code(), Some(2));
    for extra in [
        &["--release", "v1.0.0"][..],
        &["--artifact-sha256", &"a".repeat(64)][..],
        &["--tags-sha256", &"b".repeat(64)][..],
        &["--allow-first-change", "x"][..],
    ] {
        let out = run(&server, &rollback_args(&fx, "20261109T101500Z-ab12", extra));
        assert_eq!(out.status.code(), Some(2), "{extra:?}");
    }

    let out = run(
        &server,
        &rollback_args(&fx, "20261109T101500Z-ab12", &["--check"]),
    );
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let err = error_of(&out);
    assert_eq!(err["error"]["code"], "invalid_input");
    assert!(
        err["error"]["message"]
            .as_str()
            .expect("message")
            .contains("tag_providers"),
        "{err}"
    );
    assert!(methods(&server).await.is_empty());
    assert!(!fx.repo.join(".ign").exists());
}

/// 26-12, T-26-45: the undo is guarded like a deploy. Without `--yes` an
/// unattended caller is refused `confirmation_required` before the gateway
/// is contacted, and the refusal names the run, the gateway and the check
/// that lists what it restores.
#[tokio::test]
async fn projects_rollback_run_needs_yes() {
    let fx = fixture();
    own_plant_a(&fx);
    git_ignore_runs(&fx);
    let server = MockServer::start().await;

    let out = run(&server, &rollback_args(&fx, "20261109T101500Z-ab12", &[]));
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let err = error_of(&out);
    assert_eq!(err["error"]["code"], "confirmation_required");
    let message = err["error"]["message"].as_str().expect("message");
    for needle in [
        "undo run 20261109T101500Z-ab12",
        "capgw",
        "PlantA",
        "--check --rollback-run 20261109T101500Z-ab12",
    ] {
        assert!(message.contains(needle), "{needle}: {message}");
    }
    assert!(methods(&server).await.is_empty());
    assert!(!fx.repo.join(".ign").exists());
}

/// 26-REVIEW-D IN-D4: a run id `RunId::parse` refuses is `invalid_input`
/// before the confirmation prompt could show it, before any repo read and
/// before any contact, as `deploy rollback --run` does.
#[tokio::test]
async fn projects_rollback_run_refuses_a_bad_run_id_before_the_prompt() {
    let fx = fixture();
    own_plant_a(&fx);
    git_ignore_runs(&fx);
    let server = MockServer::start().await;

    for bad in ["../x", ".hidden", "a\u{1b}[2Jb"] {
        let out = run(&server, &rollback_args(&fx, bad, &[]));
        assert_eq!(
            out.status.code(),
            Some(2),
            "{bad:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let err = error_of(&out);
        assert_eq!(err["error"]["code"], "invalid_input", "{bad:?}: {err}");
        let message = err["error"]["message"].as_str().expect("message");
        assert!(message.contains("a run id is"), "{bad:?}: {message}");
        assert!(!message.contains(bad), "{bad:?}: {message}");
    }
    assert!(methods(&server).await.is_empty());
    assert!(!fx.repo.join(".ign").exists());
}

/// 26-20 (D-02): `--help` lists `--allow-destructive` with what it lets the
/// deploy delete, and the flag conflicts with `--rollback-run` (usage,
/// exit 2).
#[tokio::test]
async fn projects_allow_destructive_flag_shape() {
    let fx = fixture();
    let server = MockServer::start().await;
    let help = run(
        &server,
        &["deploy".into(), "projects".into(), "--help".into()],
    );
    assert_eq!(help.status.code(), Some(0));
    let text = String::from_utf8_lossy(&help.stdout);
    assert!(text.contains("--allow-destructive"), "{text}");
    assert!(text.contains("tag-delete route"), "{text}");
    let out = run(
        &server,
        &rollback_args(&fx, "20261109T101500Z-ab12", &["--allow-destructive"]),
    );
    assert_eq!(out.status.code(), Some(2));
}

/// 26-REVIEW WR-06: the `--rollback-run` confirmation says what the undo
/// deletes and re-creates. With the master's tag-delete route configured it
/// names the route deletes and the re-creates; without it it keeps saying a
/// created tag cannot be removed. `--help` no longer says the undo cannot
/// remove created tags.
#[tokio::test]
async fn projects_rollback_run_prose_names_the_route_deletes() {
    let fx = fixture();
    own_plant_a(&fx);
    git_ignore_runs(&fx);
    let server = MockServer::start().await;

    let message = |configured: bool| {
        let (dir, mut cmd) = verify_ign(&server.uri());
        if configured {
            let config = dir.path().join("config.toml");
            let mut text = std::fs::read_to_string(&config).expect("config");
            text.push_str("webdev_tag_delete_secret = \"s3cret-route\"\n");
            std::fs::write(&config, text).expect("config");
            cmd.env("IGNITION_TAG_DELETE_USER_DEV", "deployer")
                .env("IGNITION_TAG_DELETE_PASSWORD_DEV", "pw");
        } else {
            cmd.env_remove("IGNITION_TAG_DELETE_USER_DEV")
                .env_remove("IGNITION_TAG_DELETE_PASSWORD_DEV");
        }
        let out = cmd
            .args(rollback_args(&fx, "20261109T101500Z-ab12", &[]))
            .output()
            .expect("spawn ign");
        assert_eq!(
            out.status.code(),
            Some(2),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let err = error_of(&out);
        assert_eq!(err["error"]["code"], "confirmation_required");
        err["error"]["message"]
            .as_str()
            .expect("message")
            .to_string()
    };
    let routed = message(true);
    assert!(
        routed.contains("removed through the tag-delete route"),
        "{routed}"
    );
    assert!(routed.contains("re-created from the pre-image"), "{routed}");
    assert!(!routed.contains("cannot be removed"), "{routed}");
    assert!(
        !routed.contains("s3cret-route"),
        "never the secret: {routed}"
    );
    let plain = message(false);
    assert!(plain.contains("cannot be removed"), "{plain}");
    assert!(plain.contains("re-created from the pre-image"), "{plain}");
    assert!(methods(&server).await.is_empty());

    let help = run(
        &server,
        &["deploy".into(), "projects".into(), "--help".into()],
    );
    let text = String::from_utf8_lossy(&help.stdout);
    assert!(
        !text.contains("existing provider cannot be removed"),
        "{text}"
    );
}

/// 26-REVIEW-D IN-D3: the deploy-projects apply action's classifier gives
/// the `provider_emptied` gate (which no flag passes) its own text (the
/// outcome stays `destructive_refused`), ahead of
/// the generic destructive branch that names downgrades and first changes,
/// and its `plan_stale` text names the owned tags as well as the project.
#[test]
fn apply_action_classifies_provider_emptied_and_tag_plan_stale() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../.github/actions/deploy-projects-apply/action.yml");
    let text = std::fs::read_to_string(&path).expect("the apply action reads");
    let at = |needle: &str| {
        text.find(needle)
            .unwrap_or_else(|| panic!("action.yml lacks {needle:?}"))
    };
    let emptied = at("/^provider_emptied\\b/");
    let generic = at("the deploy is a downgrade or a first change");
    assert!(emptied < generic, "provider_emptied is matched first");
    let branch = &text[emptied..generic];
    assert!(branch.contains("which no flag permits"), "{branch}");
    let stale = at("plan_stale: the live project");
    let line = text[stale..].lines().next().unwrap_or_default();
    assert!(line.contains("tags"), "{line}");
}

/// 27-21 (D-09, T-27-48): the apply action classifies `git_restore_failed` as
/// a failure whose message says the project is deployed and recorded, names
/// the restore reason and the saved copy from `data.git.nodes[]`, and says the
/// job must not be rerun before the repository is restored. The values come
/// out of ign's JSON, so they stay strings: the branch never reaches a shell
/// or a `run:` block, and flattens them to one line.
#[test]
fn apply_action_classifies_git_restore_failed() {
    let text = repo_file(".github/actions/deploy-projects-apply/action.yml");
    let at = |needle: &str| {
        text.find(needle)
            .unwrap_or_else(|| panic!("action.yml lacks {needle:?}"))
    };
    let start = at(
        "if (exit === 6 && data && data.ok === false && data.outcome === 'git_restore_failed') {",
    );
    let backup = at("data.outcome === 'applied_backup_unsynced'");
    let rolled = at("err.code === 'rollback_failed'");
    assert!(
        backup < start && start < rolled,
        "the branch sits between applied_backup_unsynced and rollback_failed"
    );
    let end = start
        + text[start..]
            .find("\n            }\n")
            .expect("the branch ends");
    let branch = &text[start..end];
    for needle in [
        "'git_restore_failed'",
        "data.git.nodes",
        "n.restore.reason",
        "n.save.path",
        "the project is deployed and its release is recorded",
        "the gateway\\'s .git was not restored",
        "the saved copy is at",
        "do not re-run this workflow before the repository is restored from it",
        "result(false,",
    ] {
        assert!(
            branch.contains(needle),
            "{needle:?} is missing from {branch}"
        );
    }
    // The untrusted values are only strings in the message (T-27-48).
    assert!(!branch.contains("${{"), "{branch}");
    assert!(!branch.contains("run:"), "{branch}");
    assert!(branch.contains("oneLine("), "{branch}");
    let one_line = text
        .lines()
        .find(|l| l.contains("const oneLine = "))
        .expect("the flattening helper");
    assert!(
        one_line.contains("u0000-") && one_line.contains(".slice(0, 300)"),
        "{one_line}"
    );
    // The outcome output lists it, in the action and in the reusable workflow.
    for rel in [
        ".github/actions/deploy-projects-apply/action.yml",
        ".github/workflows/deploy-projects.yml",
    ] {
        let file = repo_file(rel);
        let desc = file
            .lines()
            .find(|l| l.contains("Classified outcome of the apply"))
            .unwrap_or_else(|| panic!("{rel}: no outcome description"));
        assert!(desc.contains("git_restore_failed"), "{rel}: {desc}");
    }
}

/// 27-37: when a node's reason is `backup_project_json_missing`, the headline
/// carries the restart consequence and the put-back step, and does not send
/// the operator to restore `.git` from the copy. Other reasons keep the
/// restore-from-copy headline.
#[test]
fn apply_action_classifies_backup_project_json_missing() {
    let text = repo_file(".github/actions/deploy-projects-apply/action.yml");
    let start = text
        .find("if (exit === 6 && data && data.ok === false && data.outcome === 'git_restore_failed') {")
        .expect("the git_restore_failed branch");
    let end = start
        + text[start..]
            .find("\n            }\n")
            .expect("the branch ends");
    let branch = &text[start..end];
    for needle in [
        "backup_project_json_missing",
        "next restart",
        "put project.json back on the backup",
        "ign does not repair",
        "do not restart the backup or re-run this workflow until project.json is back",
    ] {
        assert!(
            branch.contains(needle),
            "{needle:?} is missing from {branch}"
        );
    }
    // The restore-from-copy headline stays for the other reasons.
    for needle in [
        "the gateway\\'s .git was not restored",
        "do not re-run this workflow before the repository is restored from it",
    ] {
        assert!(
            branch.contains(needle),
            "{needle:?} is missing from {branch}"
        );
    }
    // The untrusted values are only strings in the message (T-27-48).
    assert!(!branch.contains("${{"), "{branch}");
    assert!(!branch.contains("run:"), "{branch}");
    assert!(branch.contains("oneLine("), "{branch}");
}

/// 27-45 (F4): a write whose target changed under the lock ends the node with
/// the restore reason `git_changed`. The headline says the repository is the
/// other writer's, with the earlier writes in place, and does not send the
/// operator to restore `.git` from the copy; other reasons keep the
/// restore-from-copy headline.
#[test]
fn apply_action_classifies_git_changed() {
    let text = repo_file(".github/actions/deploy-projects-apply/action.yml");
    let start = text
        .find("if (exit === 6 && data && data.ok === false && data.outcome === 'git_restore_failed') {")
        .expect("the git_restore_failed branch");
    let end = start
        + text[start..]
            .find("\n            }\n")
            .expect("the branch ends");
    let branch = &text[start..end];
    for needle in [
        "git_changed",
        "changed while ign was writing it",
        "the writes before it, the index first, are in place",
        "check the repository\\'s state on the gateway",
        "do not put the saved copy over it without checking",
        "then deploy again",
    ] {
        assert!(
            branch.contains(needle),
            "{needle:?} is missing from {branch}"
        );
    }
    // The untrusted values are only strings in the message (T-27-48).
    assert!(!branch.contains("${{"), "{branch}");
    assert!(!branch.contains("run:"), "{branch}");
    assert!(branch.contains("oneLine("), "{branch}");
}

/// 27-45: every restore reason word the engine can answer has a row in the
/// README reason table and is named in the `restore.reason` list, and the
/// `git_changed` row says what changed and what to do.
#[test]
fn readme_restore_reasons_cover_every_word() {
    use ignition_core::deploy::git_handover::RESTORE_REASONS;
    let readme = repo_file("README.md");
    let list_at = readme
        .find("- `restore.reason` is one of the words of the table in")
        .expect("the restore.reason list");
    let list_end = list_at + readme[list_at..].find("\n- ").expect("the list item ends");
    let list: String = readme[list_at..list_end]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    for word in RESTORE_REASONS {
        assert!(
            list.contains(&format!("`{word}`")),
            "the restore.reason list lacks {word}: {list}"
        );
        assert!(
            readme.contains(&format!("\n| `{word}` |")),
            "the reason table lacks a row for {word}"
        );
    }
    let row_at = readme
        .find("\n| `git_changed` |")
        .expect("the git_changed row");
    let row = &readme[row_at + 1..row_at + 1 + readme[row_at + 1..].find('\n').expect("row end")];
    for needle in [
        "a ref, `HEAD`, `config` or `index` changed after the run read the repository",
        "the index first",
        "check the repository's state on the gateway, then deploy again",
        "the saved copy is kept",
    ] {
        assert!(row.contains(needle), "{needle:?} is missing from {row}");
    }
}

/// The generic destructive branch's headline names every cause it covers,
/// release drift included: files or tags that match neither release.
#[test]
fn apply_action_destructive_headline_names_release_drift() {
    let text = repo_file(".github/actions/deploy-projects-apply/action.yml");
    let at = text
        .find("the deploy is a downgrade or a first change")
        .expect("the generic destructive headline");
    let line = text[at..].lines().next().unwrap_or_default();
    assert!(
        line.contains("release drift") && line.contains("match neither release"),
        "{line}"
    );
    // I5: the action passes `--allow-downgrade` when its input says so,
    // and no other allow flag.
    assert!(
        line.contains("passes only --allow-downgrade, and only when allow-downgrade is true"),
        "{line}"
    );
}

/// 27-36 (WR-07, the 27-26 checkpoint, option-a): the apply action names a git
/// gate refusal by its own cause. `git_unpushed`, `git_not_merged` and
/// `git_dirty` end as kind `git_work_refused`; `git_sync_hazard` as
/// `git_sync_hazard_refused`. Both are matched before the generic destructive
/// branch, which keeps "a downgrade or a first change" for the rest.
#[test]
fn apply_action_classifies_git_gate_refusals() {
    let text = repo_file(".github/actions/deploy-projects-apply/action.yml");
    let at = |needle: &str| {
        text.find(needle)
            .unwrap_or_else(|| panic!("action.yml lacks {needle:?}"))
    };
    let generic = at("the deploy is a downgrade or a first change");
    let work = at("/^(git_unpushed|git_not_merged|git_dirty)\\b/");
    let hazard = at("/^git_sync_hazard\\b/");
    assert!(
        work < generic && hazard < generic,
        "both git branches come before the generic destructive branch"
    );
    let end = |from: usize| {
        from + text[from..]
            .find("\n              }\n")
            .expect("the branch ends")
    };
    let work_branch = &text[work..end(work)];
    for needle in [
        "'git_work_refused'",
        "the gateway repository holds work the release lacks",
        "push it and merge it",
        "--discard-gateway-changes",
        "nothing was written",
        "errDetails()",
    ] {
        assert!(
            work_branch.contains(needle),
            "{needle:?} is missing from {work_branch}"
        );
    }
    let hazard_branch = &text[hazard..end(hazard)];
    for needle in [
        "'git_sync_hazard_refused'",
        "git.yaml",
        "--allow-git-sync-hazards",
        "nothing was written",
        "errDetails()",
    ] {
        assert!(
            hazard_branch.contains(needle),
            "{needle:?} is missing from {hazard_branch}"
        );
    }
    // Neither is a downgrade or a first change.
    assert!(
        !work_branch.contains("downgrade") && !hazard_branch.contains("downgrade"),
        "{work_branch} {hazard_branch}"
    );
    // The values stay strings: no shell, no run: block.
    for branch in [work_branch, hazard_branch] {
        assert!(
            !branch.contains("${{") && !branch.contains("run:"),
            "{branch}"
        );
    }
    // The outcome output lists both kinds.
    for rel in [
        ".github/actions/deploy-projects-apply/action.yml",
        ".github/workflows/deploy-projects.yml",
    ] {
        let file = repo_file(rel);
        let desc = file
            .lines()
            .find(|l| l.contains("Classified outcome of the apply"))
            .unwrap_or_else(|| panic!("{rel}: no outcome description"));
        assert!(
            desc.contains("git_work_refused") && desc.contains("git_sync_hazard_refused"),
            "{rel}: {desc}"
        );
    }
    // The README names the kinds, and no longer calls every
    // `destructive_change_refused` a downgrade or a first change.
    let readme = repo_file("README.md");
    for kind in ["git_work_refused", "git_sync_hazard_refused"] {
        assert!(readme.contains(kind), "README lacks {kind}");
    }
    assert!(
        readme.contains("`git_unpushed`, `git_not_merged` or `git_dirty`")
            && readme.contains("`git_sync_hazard`"),
        "the README paragraph names the git gates"
    );
}

/// 27-36 (WR-06, D-07): on an unverified import of a git-managed project the
/// action says that the printed restore command's import removes the gateway
/// `.git` again, that it must be copied aside first and put back after, and
/// it carries a failed K11 git restore's reason and save path from
/// `data.git.nodes[]` through `oneLine`.
#[test]
fn apply_action_k11_names_git_repository() {
    let text = repo_file(".github/actions/deploy-projects-apply/action.yml");
    let start = text
        .find("if (exit === 6 && data && (data.outcome === 'imported_unverified'")
        .expect("the imported_unverified branch");
    let end = start
        + text[start..]
            .find("\n            }\n")
            .expect("the branch ends");
    let branch = &text[start..end];
    for needle in [
        "data.git",
        "removes the gateway\\'s .git again",
        "copy it aside first and put it back after",
        "n.restore.reason",
        "n.save.path",
        "oneLine(",
        "restore command: ' + restore",
    ] {
        assert!(
            branch.contains(needle),
            "{needle:?} is missing from {branch}"
        );
    }
    // The values stay strings: no shell, no run: block.
    assert!(
        !branch.contains("${{") && !branch.contains("run:"),
        "{branch}"
    );
    // The README says the same, next to the K11 text.
    let readme = repo_file("README.md");
    assert!(
        readme.contains("removes the gateway's `.git` again"),
        "README lacks the K11 git note"
    );
}

// ---------------------------------------------------------------------------
// The apply action takes a rehearsal: `rehearsal-id` and `rehearsal-artifact`.
// ---------------------------------------------------------------------------

/// The declared block of one action input: the lines under `  <name>:`.
fn action_input_block(text: &str, name: &str) -> String {
    let inputs = text.split("\noutputs:").next().expect("inputs come first");
    let at = inputs
        .find(&format!("\n  {name}:\n"))
        .unwrap_or_else(|| panic!("action.yml declares no {name} input"));
    inputs[at..]
        .lines()
        .skip(2)
        .take_while(|l| l.starts_with("    "))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The text of the `if` branch that opens at `opener` in a run block: up to
/// the first `fi` at the block's own indent (eight spaces).
fn run_branch<'a>(run: &'a str, opener: &str) -> &'a str {
    let at = run
        .find(opener)
        .unwrap_or_else(|| panic!("the run block lacks {opener:?}"));
    let end = run[at..]
        .find("\n        fi\n")
        .unwrap_or_else(|| panic!("the branch {opener:?} does not end"));
    &run[at..at + end]
}

/// Whether `id` has the shape `RunId::generate` mints: `YYYYMMDDTHHMMSSZ`,
/// `-`, then exactly six lowercase hex characters.
fn is_generated_run_id_shape(id: &str) -> bool {
    let b = id.as_bytes();
    b.len() == 8 + 1 + 6 + 1 + 1 + 6
        && b[..8].iter().all(u8::is_ascii_digit)
        && b[8] == b'T'
        && b[9..15].iter().all(u8::is_ascii_digit)
        && b[15] == b'Z'
        && b[16] == b'-'
        && b[17..]
            .iter()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(c))
}

/// The apply action takes a rehearsal. Both inputs are optional and empty by
/// default; with an id set, the ign command line gets `--rehearsal <id>` in a
/// branch on a non-empty id; the id is checked against the shape the id
/// generator in ignition-core mints; and only the artifact's `deploy` tree
/// (never the artifact root, which also holds the rehearse step's two
/// envelopes) is copied to `.ign/deploy` of the project repo before ign runs.
#[test]
fn apply_action_passes_the_rehearsal() {
    let text = repo_file(".github/actions/deploy-projects-apply/action.yml");
    for name in ["rehearsal-id", "rehearsal-artifact"] {
        let block = action_input_block(&text, name);
        assert!(block.contains("required: false"), "{name}: {block}");
        assert!(block.contains("default: ''"), "{name}: {block}");
    }

    let steps = steps_of(&text);
    let step = step_named(&steps, "Run ign deploy projects");
    // The inputs reach the shell as step environment, never inside run:.
    for line in [
        "IGN_REHEARSAL_ID: ${{ inputs.rehearsal-id }}",
        "IGN_REHEARSAL_ARTIFACT: ${{ inputs.rehearsal-artifact }}",
    ] {
        assert!(step.contains(line), "the ign step lacks {line}");
    }
    let run = run_block(step).expect("the ign step runs a script");
    assert!(
        !run.contains("${{") && !run.contains("inputs.rehearsal"),
        "a rehearsal input is named inside run:"
    );

    // The branch on a non-empty id builds the flag; the ign command line
    // expands it, after the branch.
    let branch = run_branch(&run, "if [ -n \"${IGN_REHEARSAL_ID:-}\" ]; then");
    assert!(
        branch.contains("rehearsal_args=(--rehearsal \"$IGN_REHEARSAL_ID\")"),
        "{branch}"
    );
    let branch_end = run.find(branch).expect("the branch is in the run") + branch.len();
    let ign_at = run
        .find("\"$IGN_BIN\" deploy projects")
        .expect("the ign command line");
    let command_len = run[ign_at..]
        .find("> \"$out/projects.stdout.json\"")
        .expect("the command redirects stdout");
    let command = &run[ign_at..ign_at + command_len];
    assert!(branch_end < ign_at, "the flag is built before ign runs");
    assert!(
        command.contains("${rehearsal_args[@]+\"${rehearsal_args[@]}\"}"),
        "{command}"
    );
    assert_eq!(
        run.matches("--rehearsal ").count(),
        1,
        "--rehearsal is built in exactly one place"
    );

    // The copy: the artifact's `deploy` tree only, into `.ign/deploy`, in the
    // same branch (so before ign runs) and before the start marker is touched
    // (so the stage step does not take the rehearsal's run directories for
    // this apply's).
    assert!(
        branch.contains("cp -R -- \"$art_src/deploy/.\" \"$ign_dir/deploy/\""),
        "{branch}"
    );
    assert!(
        !branch.contains("\"$art_src/.\"") && !branch.contains("\"$art_src\"/. "),
        "the artifact root must not be copied into .ign/: {branch}"
    );
    assert!(
        run.find("ign_dir=\"$repo/.ign\"").is_some_and(|at| at
            < run
                .find("printf '%s\\n' \"$IGN_STATE_NONCE\" > \"$out/.apply-start\"")
                .expect("the start marker")),
        "the copy comes before the start marker"
    );

    // The id's shape is the generator's: six lowercase hex characters, not
    // the open `[0-9a-f]+`. The YAML cites its source, and the shape check
    // below fails when the generator changes.
    let re = "^[0-9]{8}T[0-9]{6}Z-[0-9a-f]{6}$";
    assert!(text.contains(re), "action.yml lacks the id shape {re}");
    assert!(
        text.contains("RunId::generate_at")
            && text.contains("crates/ignition-core/src/deploy/apply/run_store.rs"),
        "the id shape does not cite the generator"
    );
    for _ in 0..50 {
        let id = ignition_core::deploy::apply::run_store::RunId::generate();
        assert!(
            is_generated_run_id_shape(id.as_str()),
            "the generator minted {id:?}, which does not have the shape {re}"
        );
    }
    assert!(is_generated_run_id_shape("20261015T142233Z-a1b2c3"));
    assert!(!is_generated_run_id_shape("20261015T142233Z-a1b2c3d"));

    // The README documents both inputs in the apply action's table.
    let readme = repo_file("README.md");
    let table = readme
        .split("Inputs of the `deploy-projects-apply` action:")
        .nth(1)
        .and_then(|t| t.split("The check action outputs").next())
        .expect("the apply action's input table");
    for needle in ["| `rehearsal-id`", "| `rehearsal-artifact`", "--rehearsal"] {
        assert!(table.contains(needle), "the README table lacks {needle}");
    }
}

/// Exactly one of the two rehearsal inputs is a refusal before ign runs, in
/// the handoff step (before any checkout or download) and again in the ign
/// step (before the artifact is copied). A rehearsal artifact without the
/// record for the id is refused before ign runs too, and the id is checked
/// before it is used in a path.
#[test]
fn apply_action_refuses_half_a_rehearsal() {
    let text = repo_file(".github/actions/deploy-projects-apply/action.yml");
    let steps = steps_of(&text);

    // The handoff step reads its inputs bare (its environment always sets
    // them); the ign step, which runs without `set -e`, defaults them.
    for (name, body, id, artifact) in [
        (
            "Check the check-job handoff and the apply inputs",
            "apply-handoff",
            "\"$IGN_REHEARSAL_ID\"",
            "\"$IGN_REHEARSAL_ARTIFACT\"",
        ),
        (
            "Run ign deploy projects",
            "run-apply",
            "\"${IGN_REHEARSAL_ID:-}\"",
            "\"${IGN_REHEARSAL_ARTIFACT:-}\"",
        ),
    ] {
        let step = step_named(&steps, name);
        assert!(
            step.contains("IGN_REHEARSAL_ID: ${{ inputs.rehearsal-id }}")
                && step.contains("IGN_REHEARSAL_ARTIFACT: ${{ inputs.rehearsal-artifact }}"),
            "{name}: the step lacks both inputs in its environment"
        );
        let run = run_block(step).expect("the step runs a script");
        assert!(run.contains(body), "{name}: the {body} body moved");
        assert!(!run.contains("inputs.rehearsal"), "{name}: {run}");
        // Either one set, and not the other: refused, nothing was applied.
        let half = run_branch(&run, &format!("if [ -n {id} ] || [ -n {artifact} ]; then"));
        assert!(
            half.contains(&format!("[ -z {id} ] || [ -z {artifact} ]")),
            "{name}: {half}"
        );
        assert!(
            half.contains("rehearsal-id and rehearsal-artifact must be given together")
                && half.contains("nothing was applied"),
            "{name}: {half}"
        );
        assert!(
            half.contains("fail "),
            "{name}: the refusal is a failure, not a warning: {half}"
        );
    }

    // The handoff step is the first step: it refuses before any checkout.
    let first = steps.first().expect("the action has steps");
    assert!(
        first.contains("name: Check the check-job handoff and the apply inputs"),
        "{first}"
    );

    // In the ign step: the id is checked, then the record must be in the
    // artifact's deploy tree, all before the copy and before ign runs.
    let run = run_block(step_named(&steps, "Run ign deploy projects")).expect("the ign script");
    let branch = run_branch(&run, "if [ -n \"${IGN_REHEARSAL_ID:-}\" ]; then");
    let at = |needle: &str| {
        branch
            .find(needle)
            .unwrap_or_else(|| panic!("the rehearsal branch lacks {needle:?}: {branch}"))
    };
    let shape = at("=~ ^[0-9]{8}T[0-9]{6}Z-[0-9a-f]{6}$");
    let record = at("/rehearsals/\"$IGN_REHEARSAL_ID\".json");
    let symlinks = at("! -type d ! -type f");
    let copy = at("cp -R --");
    assert!(
        shape < record && record < copy && symlinks < copy,
        "the id, the record and the symlink checks come before the copy: {branch}"
    );
    assert!(
        branch.contains("holds no deploy/<gateway>/rehearsals/$IGN_REHEARSAL_ID.json")
            && branch.contains("nothing was applied"),
        "{branch}"
    );
    // The destination `.ign` and `.ign/deploy` are real directories.
    assert!(
        branch.contains("[ -L \"$ign_dir\" ]") && branch.contains("[ -L \"$ign_dir/deploy\" ]"),
        "{branch}"
    );
}

/// The apply action ends a missing rehearsal (`rehearsal_required`, exit 2)
/// and a stale one (`rehearsal_stale`, exit 6) as their own kinds, each with a
/// headline that says nothing was written, before the catch-all of its exit
/// code. ign's message text is `errDetails()`; no value reaches a shell.
#[test]
fn apply_action_classifies_rehearsal_refusals() {
    let text = repo_file(".github/actions/deploy-projects-apply/action.yml");
    let at = |needle: &str| {
        text.find(needle)
            .unwrap_or_else(|| panic!("action.yml lacks {needle:?}"))
    };
    let usage = at("failed: pipeline bug (exit 2");
    let generic_error = at("' failed (exit ' + exit + ', ' + str(err.code) + ')'");
    let required = at("err.code === 'rehearsal_required'");
    let stale = at("err.code === 'rehearsal_stale'");
    assert!(
        required < usage,
        "rehearsal_required is matched before usage"
    );
    assert!(
        stale < generic_error,
        "rehearsal_stale is matched before the generic error"
    );
    // Each exit's own branch: required is a usage-class (exit 2) refusal,
    // stale a target-state (exit 6) one.
    let exit2 = at("if (exit === 2) {");
    assert!(
        exit2 < required,
        "rehearsal_required sits in the exit 2 block"
    );
    let exit6 = at("if (exit === 6 && err && err.code === 'rehearsal_stale')");
    assert!(
        exit6 < stale,
        "rehearsal_stale is matched under exit 6, not exit 2"
    );

    let required_branch = &text[required
        ..required
            + text[required..]
                .find("\n              }\n")
                .expect("the branch ends")];
    let stale_branch = &text[stale
        ..stale
            + text[stale..]
                .find("\n            }\n")
                .expect("the branch ends")];
    for (kind, branch) in [
        ("'rehearsal_required'", required_branch),
        ("'rehearsal_stale'", stale_branch),
    ] {
        for needle in [kind, "nothing was written", "errDetails()", "rehearsal"] {
            assert!(
                branch.contains(needle),
                "{needle:?} is missing from {branch}"
            );
        }
        // The values stay strings: no shell, no run: block.
        assert!(
            !branch.contains("${{") && !branch.contains("run:"),
            "{branch}"
        );
    }

    // The outcome output lists both kinds, here and in the README.
    let desc = text
        .lines()
        .find(|l| l.contains("Classified outcome of the apply"))
        .expect("the outcome description");
    assert!(
        desc.contains("rehearsal_required") && desc.contains("rehearsal_stale"),
        "{desc}"
    );
    let readme = repo_file("README.md");
    let kinds = readme
        .split("`outcome` is one of")
        .nth(1)
        .and_then(|t| {
            t.split("Inputs of the `deploy-projects.yml` workflow")
                .next()
        })
        .expect("the README's outcome list");
    assert!(
        kinds.contains("`rehearsal_required`") && kinds.contains("`rehearsal_stale`"),
        "{kinds}"
    );
}

/// CodeRabbit #57: the hand restore of a saved `.git` names the right
/// ledger root for each kind of node: a `local` node's save is below its data
/// directory, an `ssh` node's below the deploy account's home
/// (`LedgerRoot::for_node`), and `save.path` is relative to that root.
#[test]
fn readme_hand_restore_names_the_ledger_root_per_node() {
    let readme = repo_file("README.md");
    let start = readme
        .find("- **Putting the saved copy back by hand.**")
        .expect("the hand-restore paragraph");
    let end = start + readme[start..].find("\n\n").expect("the paragraph ends");
    let text = readme[start..end]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    for needle in [
        "the data directory of a `local` node",
        "the deploy account's home of an `ssh` node",
        "relative to the node's root",
        "<root>/ign-deploy/<gateway>/projects/<project>/git-save/<run-id>/repo",
    ] {
        assert!(text.contains(needle), "{needle:?} is missing: {text}");
    }
    assert!(!text.contains("below the node's data directory."), "{text}");
}

/// CodeRabbit #57: the Linux grant also opens the project's existing `.git`
/// to the deploy account: the default ACL entries reach only what is created
/// later, so without it the `git_write_access` probe inside `.git` fails.
#[test]
fn readme_linux_grant_covers_an_existing_git() {
    let readme = repo_file("README.md");
    let start = readme
        .find("**Write access and the grant.**")
        .expect("the grant paragraph");
    let end = start
        + readme[start..]
            .find("- *Windows*")
            .expect("the Windows grant");
    let linux = &readme[start..end];
    assert!(
        linux.contains("setfacl -R -m u:<deploy-account>:rwX \"$P/.git\""),
        "{linux}"
    );
    assert!(
        linux.contains("-type d -exec setfacl -d -m u:<deploy-account>:rwX"),
        "{linux}"
    );
}

// ---------------------------------------------------------------------------
// 27-20 (D-23, checker W16): the composite actions and the git token.
// ---------------------------------------------------------------------------

/// The text of a file below the repo root, with LF line ends (a Windows
/// checkout converts them to CRLF, and the needles here are LF).
fn repo_file(rel: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(rel);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        .replace("\r\n", "\n")
}

const CHECK_ACTION: &str = ".github/actions/deploy-projects-check/action.yml";
const APPLY_ACTION: &str = ".github/actions/deploy-projects-apply/action.yml";
const REHEARSE_ACTION: &str = ".github/actions/deploy-projects-rehearse/action.yml";

/// The three composite actions that run `ign deploy projects` over a project
/// checkout and read its git remote, as `(path, text)`. The rollback action
/// is not among them: `--rollback-run` reads the gateway host's copy of a run
/// and takes no `git-token` (see `rollback_action_*`).
fn deploy_actions() -> [(&'static str, String); 3] {
    [
        (CHECK_ACTION, repo_file(CHECK_ACTION)),
        (APPLY_ACTION, repo_file(APPLY_ACTION)),
        (REHEARSE_ACTION, repo_file(REHEARSE_ACTION)),
    ]
}

/// The steps of a composite action or workflow job as text, each from its
/// `- name:` line (a six-space-or-less list item below `steps:`) to the next.
fn steps_of(text: &str) -> Vec<String> {
    let mut steps: Vec<String> = Vec::new();
    let mut in_steps = false;
    for line in text.lines() {
        if line.trim_end() == "  steps:" || line.trim_end() == "    steps:" {
            in_steps = true;
            continue;
        }
        if !in_steps {
            continue;
        }
        let item = line.starts_with("    - ") || line.starts_with("      - ");
        if item {
            steps.push(String::new());
        }
        if let Some(step) = steps.last_mut() {
            step.push_str(line);
            step.push('\n');
        }
    }
    steps
}

/// The `run:` block of a step: the lines under `run: |` that are indented
/// deeper than the key.
fn run_block(step: &str) -> Option<String> {
    let mut lines = step.lines();
    let key = lines.find(|l| l.trim_start().starts_with("run: |"))?;
    let indent = key.len() - key.trim_start().len();
    let mut block = String::new();
    for line in lines {
        let here = line.len() - line.trim_start().len();
        if !line.trim().is_empty() && here <= indent {
            break;
        }
        block.push_str(line);
        block.push('\n');
    }
    Some(block)
}

fn step_named<'a>(steps: &'a [String], name: &str) -> &'a str {
    steps
        .iter()
        .find(|s| {
            s.lines()
                .next()
                .is_some_and(|l| l.contains(&format!("name: {name}")))
        })
        .unwrap_or_else(|| panic!("no step named {name:?}"))
}

/// Every action that runs ign over a project (check, apply, rehearse) checks
/// the project out with its full history, keeps the checkout
/// credential-free and declares the optional `git-token` input.
#[test]
fn actions_fetch_full_history() {
    for (path, text) in deploy_actions() {
        let steps = steps_of(&text);
        let checkout = step_named(&steps, "Checkout project");
        assert!(checkout.contains("path: project"), "{path}: {checkout}");
        assert!(checkout.contains("fetch-depth: 0"), "{path}: {checkout}");
        assert!(
            checkout.contains("persist-credentials: false"),
            "{path}: {checkout}"
        );
        // The targets checkout stays sparse and shallow.
        let targets = step_named(&steps, "Checkout targets");
        assert!(!targets.contains("fetch-depth"), "{path}: {targets}");

        let inputs = text.split("\noutputs:").next().expect("inputs come first");
        let at = inputs
            .find("\n  git-token:\n")
            .unwrap_or_else(|| panic!("{path} declares no git-token input"));
        let declared = &inputs[at..];
        let block: String = declared
            .lines()
            .skip(2)
            .take_while(|l| l.starts_with("    "))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(block.contains("required: false"), "{path}: {block}");
        assert!(block.contains("default: ''"), "{path}: {block}");
        assert!(block.contains("https"), "{path}: {block}");
        assert!(block.contains("ssh"), "{path}: {block}");
    }
}

/// The token never appears in `run:` text, in any of the three actions or in
/// the reusable workflow: it is handed over as step environment only (a
/// `${{ }}` expression in a script is script injection and a log leak).
#[test]
fn actions_token_not_in_run_text() {
    let mut files: Vec<(&str, String)> = deploy_actions().into_iter().collect();
    files.push((
        ".github/workflows/deploy-projects.yml",
        repo_file(".github/workflows/deploy-projects.yml"),
    ));
    for (path, text) in &files {
        let mut runs = 0;
        for step in steps_of(text) {
            if let Some(run) = run_block(&step) {
                runs += 1;
                for needle in [
                    "git-token",
                    "IGNITION_GIT_TOKEN",
                    "IGN_GIT_TOKEN",
                    "extraheader",
                ] {
                    assert!(
                        !run.contains(needle),
                        "{path}: a run: block names {needle}:\n{run}"
                    );
                }
            }
        }
        assert!(runs >= 3, "{path}: the run: blocks were not found ({runs})");
    }
}

/// Checker W16: no action or workflow decides where the token is sent. ign
/// derives the scope from the matched remote; the actions hand it over as one
/// step environment variable and add no git configuration for it.
#[test]
fn actions_token_scope_not_hardcoded() {
    let workflow = repo_file(".github/workflows/deploy-projects.yml");
    for (path, text) in deploy_actions()
        .iter()
        .map(|(p, t)| (*p, t.as_str()))
        .chain([(".github/workflows/deploy-projects.yml", workflow.as_str())])
    {
        assert!(
            !text.to_ascii_lowercase().contains("extraheader"),
            "{path} names an extraheader scope"
        );
        for line in text.lines().filter(|l| l.contains("GIT_CONFIG_VALUE_")) {
            assert!(
                !line.contains("token"),
                "{path}: a GIT_CONFIG_VALUE_ entry reads a token: {line}"
            );
        }
    }
    for (path, text) in deploy_actions() {
        // `inputs.git-token` is used exactly once: the ign step's
        // environment, under the one name ign reads.
        let uses: Vec<&str> = text
            .lines()
            .filter(|l| l.contains("inputs.git-token"))
            .collect();
        assert_eq!(uses.len(), 1, "{path}: {uses:?}");
        assert_eq!(
            uses[0].trim(),
            "IGNITION_GIT_TOKEN: ${{ inputs.git-token }}",
            "{path}"
        );
        let steps = steps_of(&text);
        let ign: Vec<&String> = steps
            .iter()
            .filter(|s| s.contains("IGNITION_GIT_TOKEN: ${{ inputs.git-token }}"))
            .collect();
        assert_eq!(ign.len(), 1, "{path}");
        assert!(ign[0].contains("id: run"), "{path}: {}", ign[0]);
        let env_at = ign[0].find("      env:").expect("the step has an env");
        let run_at = ign[0].find("      run:").expect("the step runs");
        let line_at = ign[0]
            .find("IGNITION_GIT_TOKEN: ${{ inputs.git-token }}")
            .expect("mapped");
        assert!(
            env_at < line_at && line_at < run_at,
            "{path}: env of the ign step"
        );
        // The step that runs ign is the one that checks git is on PATH.
        assert!(ign[0].contains("\"$IGN_BIN\" deploy projects"), "{path}");
    }
    // The reusable workflow passes one optional secret through, by name.
    assert!(
        workflow.contains("IGN_GIT_TOKEN:\n"),
        "the secret is declared"
    );
    assert_eq!(
        workflow
            .lines()
            .filter(|l| l.trim() == "git-token: ${{ secrets.IGN_GIT_TOKEN }}")
            .count(),
        2,
        "both jobs pass it"
    );
}

// ---------------------------------------------------------------------------
// The rehearse action: `deploy-projects-rehearse`.
// ---------------------------------------------------------------------------

/// The input names an action declares, in file order: the two-space keys
/// between `inputs:` and `outputs:`.
fn action_input_names(text: &str) -> Vec<String> {
    let inputs = text
        .split("\ninputs:\n")
        .nth(1)
        .and_then(|t| t.split("\noutputs:").next())
        .expect("the action declares inputs");
    inputs
        .lines()
        .filter(|l| l.starts_with("  ") && !l.starts_with("   ") && l.trim_end().ends_with(':'))
        .map(|l| l.trim().trim_end_matches(':').to_string())
        .collect()
}

/// The output names an action declares, in file order.
fn action_output_names(text: &str) -> Vec<String> {
    let outputs = text
        .split("\noutputs:\n")
        .nth(1)
        .and_then(|t| t.split("\nruns:").next())
        .expect("the action declares outputs");
    outputs
        .lines()
        .filter(|l| l.starts_with("  ") && !l.starts_with("   ") && l.trim_end().ends_with(':'))
        .map(|l| l.trim().trim_end_matches(':').to_string())
        .collect()
}

/// The `value:` of one declared output.
fn action_output_value(text: &str, name: &str) -> String {
    let outputs = text
        .split("\noutputs:\n")
        .nth(1)
        .and_then(|t| t.split("\nruns:").next())
        .expect("the action declares outputs");
    let outputs = format!("\n{outputs}");
    let at = outputs
        .find(&format!("\n  {name}:\n"))
        .unwrap_or_else(|| panic!("action.yml declares no {name} output"));
    outputs[at..]
        .lines()
        .skip(2)
        .take_while(|l| l.starts_with("    "))
        .find_map(|l| l.trim().strip_prefix("value: ").map(str::to_string))
        .unwrap_or_else(|| panic!("the {name} output has no value"))
}

/// The `required:` and `default:` lines of one input: its contract, without
/// the prose of its description.
fn input_contract(text: &str, name: &str) -> Vec<String> {
    action_input_block(text, name)
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("required:") || l.starts_with("default:"))
        .map(str::to_string)
        .collect()
}

/// A `shared:` block of an action, marker lines included: the text the
/// actions and workflows keep byte for byte the same. Shell blocks are marked
/// with `#`, script blocks of a github-script step with `//`.
fn shared_block(text: &str, name: &str) -> String {
    let lead = if text.contains(&format!("// >>> shared:{name}\n")) {
        "//"
    } else {
        "#"
    };
    let open = format!("{lead} >>> shared:{name}");
    let close = format!("{lead} <<< shared:{name}");
    let start = text
        .find(&open)
        .unwrap_or_else(|| panic!("no {open} marker"));
    let len = text[start..]
        .find(&close)
        .unwrap_or_else(|| panic!("no {close} marker"))
        + close.len();
    text[start..start + len].to_string()
}

/// A run block without its comment lines: the code only.
fn code_of(run: &str) -> String {
    run.lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The rehearse action takes the check action's inputs with the same names,
/// requirements and defaults, plus its own; it outputs the rehearsal's id,
/// verdict, failed step and tag hash, and the artifact's name. Nothing else
/// is declared.
#[test]
fn rehearse_action_declares_its_inputs_and_outputs() {
    let text = repo_file(REHEARSE_ACTION);
    let check = repo_file(CHECK_ACTION);

    // Copied from the check action: `git-token` too, which every action that
    // runs ign over a project checkout takes (the actions_* tests above).
    let copied = [
        "env",
        "ign-version",
        "release",
        "master-profile",
        "master-url",
        "check-token",
        "check-ssh-key",
        "ssh-key-env",
        "targets-token",
        "targets-repository",
        "targets-ref",
        "targets-dir",
        "repo-dir",
        "ssl-verify",
        "verify-attestation",
        "git-token",
        "project-ref",
        "allow-downgrade",
    ];
    for name in copied {
        let want = input_contract(&check, name);
        assert!(!want.is_empty(), "the check action's {name} has a contract");
        assert_eq!(input_contract(&text, name), want, "{name}");
    }
    // New: required, or optional with the default the brief names.
    for name in [
        "rehearsal-env",
        "rehearsal-profile",
        "rehearsal-url",
        "rehearsal-token",
    ] {
        let contract = input_contract(&text, name);
        assert_eq!(contract, ["required: true"], "{name}");
    }
    for (name, default) in [
        ("rehearsal-ssl-verify", "default: 'true'"),
        ("allow-first-change", "default: ''"),
        ("artifact-suffix", "default: ''"),
    ] {
        assert_eq!(
            input_contract(&text, name),
            ["required: false", default],
            "{name}"
        );
    }
    let mut want: Vec<String> = copied.iter().map(|s| s.to_string()).collect();
    want.extend(
        [
            "rehearsal-env",
            "rehearsal-profile",
            "rehearsal-url",
            "rehearsal-token",
            "rehearsal-ssl-verify",
            "allow-first-change",
            "artifact-suffix",
            "tag-delete-user",
            "tag-delete-password",
            "tag-delete-repo",
            "tag-delete-user-source",
            "tag-delete-role",
        ]
        .map(String::from),
    );
    let mut got = action_input_names(&text);
    got.sort();
    want.sort();
    assert_eq!(got, want, "the declared inputs");

    let outputs = action_output_names(&text);
    assert_eq!(
        outputs,
        [
            "rehearsal_id",
            "verdict",
            "failed_at",
            "tags_sha256",
            "artifact_name"
        ]
    );
    for name in ["rehearsal_id", "verdict", "failed_at", "tags_sha256"] {
        assert_eq!(
            action_output_value(&text, name),
            format!("${{{{ steps.report.outputs.{name} }}}}"),
            "{name}"
        );
    }
    assert_eq!(
        action_output_value(&text, "artifact_name"),
        "${{ steps.artifact.outputs.name }}"
    );
}

/// The ign step runs the rehearsal and nothing else: the command line is
/// exactly `--rehearse <env> [--allow-first-change <reason>] --yes --json`
/// over the same `--env`, `--release`, `--repo` and `--targets` as the check,
/// with no hash (a rehearsal is not an apply), no `--check` and none of the
/// flags the actions never pass. The step ends in an output, not a failure,
/// so the stage, upload and report steps run on every exit.
#[test]
fn rehearse_action_runs_ign_rehearse() {
    let text = repo_file(REHEARSE_ACTION);
    let check = repo_file(CHECK_ACTION);
    let steps = steps_of(&text);
    let step = step_named(&steps, "Run ign deploy projects --rehearse");
    assert!(step.contains("id: run"), "{step}");
    // The inputs reach the shell as step environment, never inside run:.
    for line in [
        "IGN_ENV: ${{ inputs.env }}",
        "IGN_RELEASE: ${{ inputs.release }}",
        "IGN_REPO_DIR: ${{ inputs.repo-dir }}",
        "IGN_SSH_KEY_ENV: ${{ steps.check_key.outputs.name }}",
        "IGN_SSH_KEY_ENV_INPUT: ${{ inputs.ssh-key-env }}",
        "IGN_MASTER_PROFILE: ${{ inputs.master-profile }}",
        "IGN_REHEARSAL_ENV: ${{ inputs.rehearsal-env }}",
        "IGN_REHEARSAL_PROFILE: ${{ inputs.rehearsal-profile }}",
        "IGN_ALLOW_FIRST_CHANGE: ${{ inputs.allow-first-change }}",
    ] {
        assert!(step.contains(line), "the ign step lacks {line}");
    }
    let run = run_block(step).expect("the ign step runs a script");
    assert!(!run.contains("${{"), "an expression inside run:");
    let code = code_of(&run);

    // The one command line, flattened.
    assert_eq!(code.matches("\"$IGN_BIN\" deploy projects").count(), 1);
    let ign_at = code
        .find("\"$IGN_BIN\" deploy projects")
        .expect("the ign command line");
    let redirect = "> \"$out/rehearse.stdout.json\" 2> \"$out/rehearse.stderr.json\"";
    let command_len = code[ign_at..]
        .find(redirect)
        .expect("the envelopes are written to the artifact's two root files");
    let flat = code[ign_at..ign_at + command_len]
        .replace("\\\n", " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert_eq!(
        flat,
        "\"$IGN_BIN\" deploy projects --env \"$IGN_ENV\" --release \"$IGN_RELEASE\" \
         --repo \"$repo\" --targets \"$IGN_TARGETS_DIR\" --rehearse \"$IGN_REHEARSAL_ENV\" \
         ${first_change_args[@]+\"${first_change_args[@]}\"} \
         ${downgrade_args[@]+\"${downgrade_args[@]}\"} --yes --json"
    );
    for never in [
        "--artifact-sha256",
        "--tags-sha256",
        "--check",
        "--rehearsal ",
        "--allow-destructive",
        "--allow-manual-undo",
        "--allow-release-drift",
    ] {
        assert!(!code.contains(never), "the ign step passes {never}");
    }

    // The reason is built in one branch, before the command, from the input.
    assert_eq!(code.matches("--allow-first-change").count(), 1);
    let init = code
        .find("first_change_args=()")
        .expect("the reason list starts empty");
    let branch = code
        .find("if [ -n \"${IGN_ALLOW_FIRST_CHANGE:-}\" ]; then")
        .expect("the reason is added when it is given");
    assert!(
        code.contains("first_change_args=(--allow-first-change \"$IGN_ALLOW_FIRST_CHANGE\")"),
        "{code}"
    );
    assert!(init < branch && branch < ign_at, "the list is built first");
    assert!(
        code.contains("case \"${IGN_ALLOW_FIRST_CHANGE:-}\" in")
            && code.contains("-*) fail \"allow-first-change"),
        "a reason that starts with '-' is refused before ign sees it"
    );

    // The marker the stage step reads is touched right before ign runs, and
    // the step ends in its exit code as an output.
    let marker = code
        .find("printf '%s\\n' \"$IGN_STATE_NONCE\" > \"$out/.rehearse-start\"")
        .expect("the start marker");
    assert!(marker < ign_at, "the marker comes before ign");
    assert!(
        code.contains("echo \"exit_code=$rc\" >> \"$GITHUB_OUTPUT\"")
            && code.trim_end().ends_with("exit 0"),
        "{code}"
    );

    // Tokens: each input is read once, in the environment of this step, and
    // becomes IGNITION_TOKEN_<UPPER(profile)> for ign alone. Both are read
    // once more by the tagDelete install step: the check token for the
    // rehearsal's read-only safety checks before the install, the rehearsal
    // token for the install on the rehearsal gateway.
    assert_eq!(
        text.matches("inputs.check-token").count(),
        2,
        "check-token is used twice"
    );
    assert!(
        step_named(&steps_of(&text), TAG_DELETE_STEP)
            .contains("IGN_MASTER_TOKEN: ${{ inputs.check-token }}"),
        "the second use is the safety checks before the tagDelete install"
    );
    assert_eq!(
        text.matches("inputs.rehearsal-token").count(),
        2,
        "rehearsal-token"
    );
    assert!(
        step_named(&steps_of(&text), TAG_DELETE_STEP)
            .contains("IGN_REHEARSAL_TOKEN: ${{ inputs.rehearsal-token }}"),
        "the second use is the tagDelete install"
    );
    assert!(
        step.contains("IGN_MASTER_TOKEN: ${{ inputs.check-token }}")
            && step.contains("IGN_REHEARSAL_TOKEN: ${{ inputs.rehearsal-token }}"),
        "{step}"
    );
    assert!(
        code.contains("var=\"IGNITION_TOKEN_$(upper \"$profile\")\"")
            && code.contains("export \"$var=$token\""),
        "{code}"
    );
    assert!(
        code.contains("setup_token \"${IGN_MASTER_PROFILE:-}\" \"${IGN_MASTER_TOKEN:-}\"")
            && code.contains(
                "setup_token \"${IGN_REHEARSAL_PROFILE:-}\" \"${IGN_REHEARSAL_TOKEN:-}\""
            ),
        "{code}"
    );
    assert!(
        code.contains("unset IGN_MASTER_TOKEN IGN_REHEARSAL_TOKEN IGN_SSH_KEY"),
        "{code}"
    );
    // Neither profile may map to the other's token variable.
    assert!(
        code.contains(
            "[ \"$(upper \"$IGN_MASTER_PROFILE\")\" = \"$(upper \"$IGN_REHEARSAL_PROFILE\")\" ]"
        ),
        "{code}"
    );

    // The check action's unset list, line for line: no IGNITION_TOKEN*,
    // IGNITION_USER, IGNITION_PASSWORD, IGNITION_PROFILE, IGNITION_YES,
    // IGNITION_JSON or tagDelete caller variable comes from the runner.
    let from = check
        .find("        for v in IGNITION_TOKEN IGNITION_USER")
        .expect("the check action's unset list");
    let tail = "done < <(compgen -v IGNITION_TAG_DELETE_ || true)";
    let len = check[from..].find(tail).expect("its last loop") + tail.len();
    let unset_list = &check[from..from + len];
    assert!(
        text.contains(unset_list),
        "the rehearse action keeps the check action's unset list:\n{unset_list}"
    );
}

/// The nonce the state step of a test invocation minted.
#[cfg(unix)]
const NONCE: &str = "4242-1-0123456789abcdef";

/// The script of the apply action's report step, run with node in a fake
/// github-script context, for `exit_code` (unset when `None`) and the start
/// marker; returns `(outcome, run_id, headline)`.
#[cfg(unix)]
fn apply_report(
    exit: Option<&str>,
    marker: Option<&str>,
    run_outcome: &str,
    staged_run_id: &str,
) -> (String, String, String) {
    let text = repo_file(APPLY_ACTION);
    let at = text
        .find("// >>> body:apply-report")
        .expect("the report body");
    let end = text.find("// <<< body:apply-report").expect("its end");
    let body: String = text[at..end]
        .lines()
        .map(|l| l.strip_prefix("          ").unwrap_or(l))
        .collect::<Vec<_>>()
        .join("\n");
    let dir = tempfile::tempdir().expect("tempdir");
    let out = dir.path().join("ign-out");
    std::fs::create_dir_all(&out).expect("mkdir");
    if let Some(nonce) = marker {
        std::fs::write(out.join(".apply-start"), format!("{nonce}\n")).expect("marker");
    }
    let harness = format!(
        "const outputs = {{}}; let failed = '';\n\
         const core = {{ setOutput: (k, v) => {{ outputs[k] = v; }}, setFailed: (m) => {{ failed = m; }}, warning: () => {{}},\n\
           summary: {{ addRaw: () => ({{ write: async () => {{}} }}) }} }};\n\
         const context = {{ serverUrl: 'https://example.test', repo: {{ owner: 'o', repo: 'r' }}, runId: 1 }};\n\
         (async () => {{\n{body}\n}})().then(() => console.log(JSON.stringify({{ outputs, failed }})));\n"
    );
    let script = dir.path().join("report.js");
    std::fs::write(&script, harness).expect("script");
    let mut cmd = std::process::Command::new("node");
    cmd.arg(&script)
        .env("RUNNER_TEMP", dir.path())
        .env("IGN_ENV", "prod")
        .env("IGN_RELEASE", "v1.4.0")
        .env("IGN_DESIGNERS_TIMEOUT", "600")
        .env("IGN_ARTIFACT", "a")
        .env("IGN_STAGED_RUN_ID", staged_run_id)
        .env("IGN_STATE_NONCE", NONCE)
        .env("IGN_RUN_OUTCOME", run_outcome);
    match exit {
        Some(e) => cmd.env("IGN_EXIT", e),
        None => cmd.env_remove("IGN_EXIT"),
    };
    let done = cmd.output().expect("node");
    assert!(
        done.status.success(),
        "{}",
        String::from_utf8_lossy(&done.stderr)
    );
    let v: Value = serde_json::from_slice(&done.stdout).expect("json");
    (
        v["outputs"]["outcome"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        v["outputs"]["run_id"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        v["failed"].as_str().unwrap_or_default().to_string(),
    )
}

/// I1: an apply whose ign step did not return is split on the start marker:
/// `not_started` (no marker: nothing was written, no run id) or
/// `not_finished` (ign started), whose `run_id` is the single run directory
/// the stage step found newer than the marker, ready for `--rollback-run`.
/// A staged id that is not a run id is never offered.
#[cfg(unix)]
#[test]
fn apply_action_splits_an_interrupted_apply_on_the_start_marker() {
    let id = "20261015T142233Z-a1b2c3";
    let (kind, run, headline) = apply_report(None, None, "failure", "");
    assert_eq!(
        (kind.as_str(), run.as_str()),
        ("not_started", ""),
        "{headline}"
    );
    assert!(headline.contains("nothing was written"), "{headline}");
    // a stray staged id without the marker is not this apply's
    let (kind, run, _) = apply_report(None, None, "failure", id);
    assert_eq!((kind.as_str(), run.as_str()), ("not_started", ""));
    let (kind, run, headline) = apply_report(Some(""), Some(NONCE), "failure", id);
    assert_eq!(
        (kind.as_str(), run.as_str()),
        ("not_finished", id),
        "{headline}"
    );
    assert!(
        headline.contains(&format!("--rollback-run {id}")) && headline.contains("do not re-run"),
        "{headline}"
    );
    let (kind, run, headline) = apply_report(None, Some(NONCE), "cancelled", "");
    assert_eq!(
        (kind.as_str(), run.as_str()),
        ("not_finished", ""),
        "{headline}"
    );
    assert!(
        headline.contains("no run directory was found"),
        "{headline}"
    );
    let (_, run, _) = apply_report(None, Some(NONCE), "failure", "../../x\n::error::y");
    assert_eq!(run, "");
}

/// Security fix: a self-hosted runner keeps its files between runs, so a
/// start marker and a run directory an earlier invocation left behind must
/// never make this one `not_finished` with that run's id. The report trusts
/// the marker only when it holds this invocation's nonce and the run step was
/// not skipped.
#[cfg(unix)]
#[test]
fn apply_report_ignores_a_leftover_start_marker() {
    let id = "20261015T142233Z-a1b2c3";
    for (marker, outcome) in [
        (Some("4242-1-ffffffffffffffff"), "skipped"),
        (Some("4242-1-ffffffffffffffff"), "failure"),
        (Some(NONCE), "skipped"),
        (Some(""), "failure"),
    ] {
        let (kind, run, headline) = apply_report(None, marker, outcome, id);
        assert_eq!(
            (kind.as_str(), run.as_str()),
            ("not_started", ""),
            "{marker:?} {outcome}: {headline}"
        );
    }
}

/// The stage step of `action`, run with bash in `dir` (the workspace and
/// RUNNER_TEMP), for this invocation's nonce and the run step's outcome;
/// returns what it wrote to GITHUB_OUTPUT.
#[cfg(unix)]
fn run_stage_step(action: &str, step: &str, dir: &Path, run_outcome: &str) -> String {
    let text = repo_file(action);
    let script = run_block(step_named(&steps_of(&text), step)).expect("a script");
    let output = dir.join("github_output");
    std::fs::write(&output, "").expect("output");
    let done = std::process::Command::new("bash")
        .arg("-c")
        .arg(&script)
        .current_dir(dir)
        .env("RUNNER_TEMP", dir)
        .env("RUNNER_OS", "Linux")
        .env("GITHUB_OUTPUT", &output)
        .env("IGN_REPO_DIR", ".")
        .env("IGN_STATE_NONCE", NONCE)
        .env("IGN_RUN_OUTCOME", run_outcome)
        .output()
        .expect("bash");
    assert!(
        done.status.success(),
        "{}{}",
        String::from_utf8_lossy(&done.stdout),
        String::from_utf8_lossy(&done.stderr)
    );
    std::fs::read_to_string(&output).expect("output")
}

/// Security fix: the apply stage step offers no run id for a leftover marker
/// and run directory when this invocation's run step was skipped or wrote no
/// marker of its own; with its own marker it offers the run it wrote.
#[cfg(unix)]
#[test]
fn apply_stage_ignores_a_leftover_marker_and_run_dir() {
    let id = "20261015T142233Z-a1b2c3";
    for (nonce, outcome, want) in [
        ("4242-1-ffffffffffffffff", "skipped", ""),
        ("4242-1-ffffffffffffffff", "failure", ""),
        (NONCE, "skipped", ""),
        (NONCE, "failure", id),
    ] {
        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("ign-out");
        std::fs::create_dir_all(&out).expect("mkdir");
        let marker = out.join(".apply-start");
        std::fs::write(&marker, format!("{nonce}\n")).expect("marker");
        let touched = std::process::Command::new("touch")
            .args(["-t", "202001010000"])
            .arg(&marker)
            .status()
            .expect("touch");
        assert!(touched.success());
        let run = dir.path().join("project/.ign/deploy/gw").join(id);
        std::fs::create_dir_all(&run).expect("mkdir");
        std::fs::write(run.join("run.json"), "{}").expect("run.json");
        let got = run_stage_step(APPLY_ACTION, "Stage deploy records", dir.path(), outcome);
        let want_line = if want.is_empty() {
            String::new()
        } else {
            format!("run_id={want}\n")
        };
        assert_eq!(got, want_line, "{nonce} {outcome}");
        assert_eq!(
            dir.path()
                .join("ign-artifacts/gw")
                .join(id)
                .join("run.json")
                .exists(),
            !want.is_empty(),
            "{nonce} {outcome}: only this invocation's run is staged"
        );
    }
}

/// Security fix: the apply, rehearse and rollback actions start by removing
/// their own state (ign-out and ign-artifacts below RUNNER_TEMP) and minting a
/// nonce, before any check that can fail; the run step writes the nonce into
/// its start marker and refuses to run ign without one; the stage and report
/// steps trust the marker only for that nonce and a run step that was not
/// skipped.
#[test]
fn actions_reset_their_state_and_trust_only_their_own_marker() {
    let reset = shared_block(&repo_file(APPLY_ACTION), "reset-state");
    for (path, marker, run_name, stage_name, report_name) in [
        (
            APPLY_ACTION,
            ".apply-start",
            "Run ign deploy projects",
            "Stage deploy records",
            "Report apply",
        ),
        (
            REHEARSE_ACTION,
            ".rehearse-start",
            "Run ign deploy projects --rehearse",
            "Stage rehearsal record",
            "Report rehearsal",
        ),
        (
            ROLLBACK_ACTION,
            ".rollback-start",
            "Run ign deploy projects --rollback-run",
            "Stage rollback records",
            "Report rollback",
        ),
    ] {
        let text = repo_file(path);
        let steps = steps_of(&text);
        let first = steps.first().expect("a first step");
        assert!(first.contains("id: state"), "{path}: {first}");
        assert!(!first.contains("if:"), "{path}: the state step always runs");
        assert_eq!(shared_block(&text, "reset-state"), reset, "{path}");
        for line in [
            "rm -rf -- \"$root/ign-out\" \"$root/ign-artifacts\"",
            "nonce=\"$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT-$(od -An -N8 -tx1 /dev/urandom | tr -d ' \\n')\"",
            "echo \"nonce=$nonce\" >> \"$GITHUB_OUTPUT\"",
        ] {
            assert!(reset.contains(line), "the reset lacks {line}");
        }
        let code = code_of(&run_block(first).expect("a script"));
        let removed = code.find("rm -rf -- ").expect("the reset");
        // One refusal comes first: a rehearsal-artifact the reset would delete.
        // It mints no nonce, so nothing an earlier run left is trusted.
        let code = match code.find("if [ -n \"$art_cleared\" ]; then") {
            Some(at) if path == APPLY_ACTION => {
                let end = code[at..].find("fi").expect("its end") + at;
                assert!(
                    end < removed,
                    "{path}: the overlap refusal precedes the reset"
                );
                format!("{}{}", &code[..at], &code[end..])
            }
            _ => code,
        };
        let removed = code.find("rm -rf -- ").expect("the reset");
        if let Some(check) = code.find("fail ") {
            assert!(
                removed < check,
                "{path}: the reset comes before every check"
            );
        }
        let run = step_named(&steps, run_name);
        assert!(
            run.contains("IGN_STATE_NONCE: ${{ steps.state.outputs.nonce }}"),
            "{path}"
        );
        let run_code = code_of(&run_block(run).expect("a script"));
        assert!(
            run_code.contains(&format!(
                "printf '%s\\n' \"$IGN_STATE_NONCE\" > \"$out/{marker}\""
            )),
            "{path}: the marker holds the nonce"
        );
        assert!(
            !run_code.contains(&format!("touch \"$out/{marker}\"")),
            "{path}"
        );
        assert!(
            run_code.contains("[ -n \"${IGN_STATE_NONCE:-}\" ] || fail"),
            "{path}: no ign without a nonce"
        );
        for name in [stage_name, report_name] {
            let step = step_named(&steps, name);
            assert!(
                step.contains("IGN_STATE_NONCE: ${{ steps.state.outputs.nonce }}"),
                "{path} {name}"
            );
            assert!(
                step.contains("IGN_RUN_OUTCOME: ${{ steps.run.outcome }}"),
                "{path} {name}"
            );
        }
        let stage = run_block(step_named(&steps, stage_name)).expect("a script");
        assert!(stage.contains("# >>> shared:trust-marker"), "{path}");
        assert_eq!(
            shared_block(&text, "trust-marker"),
            shared_block(&repo_file(APPLY_ACTION), "trust-marker"),
            "{path}"
        );
        assert!(
            text.contains(&format!("const started = startedBy('{marker}');")),
            "{path}: the report trusts the marker only through startedBy"
        );
        assert!(
            !text.contains(&format!("fs.existsSync(path.join(outDir, '{marker}'))")),
            "{path}"
        );
        assert_eq!(
            shared_block(&text, "trust-marker-js"),
            shared_block(&repo_file(APPLY_ACTION), "trust-marker-js"),
            "{path}"
        );
    }
    let block = shared_block(&repo_file(APPLY_ACTION), "trust-marker");
    for line in [
        "if [ \"${IGN_RUN_OUTCOME:-}\" != skipped ] && [ -n \"${IGN_STATE_NONCE:-}\" ] \\",
        "&& [ -f \"$marker\" ] && [ ! -L \"$marker\" ] && [ \"$(cat -- \"$marker\")\" = \"$IGN_STATE_NONCE\" ]; then",
    ] {
        assert!(block.contains(line), "the trust block lacks {line}");
    }
}

/// I1: the stage step names the run directory, the report step reads it, the
/// outputs describe both outcomes, and so does the README.
#[test]
fn apply_action_names_the_interrupted_run() {
    let text = repo_file(APPLY_ACTION);
    assert!(!text.contains("'not_run'"), "the old outcome is gone");
    let steps = steps_of(&text);
    let stage = step_named(&steps, "Stage deploy records");
    assert!(stage.contains("id: stage"), "{stage}");
    let code = code_of(&run_block(stage).expect("a script"));
    assert!(
        code.contains("if [ \"${#run_ids[@]}\" -eq 1 ] && [[ \"${run_ids[0]}\" =~ $id_re ]]; then")
            && code.contains("echo \"run_id=${run_ids[0]}\" >> \"$GITHUB_OUTPUT\""),
        "{code}"
    );
    let report = step_named(&steps, "Report apply");
    assert!(report.contains("IGN_STAGED_RUN_ID: ${{ steps.stage.outputs.run_id }}"));
    for name in ["outcome", "run_id"] {
        let out = text
            .split("\noutputs:\n")
            .nth(1)
            .and_then(|t| t.split(&format!("  {name}:\n")).nth(1))
            .and_then(|t| t.lines().next())
            .unwrap_or_default()
            .to_string();
        assert!(out.contains("not_finished"), "{name}: {out}");
    }
    let readme = repo_file("README.md");
    let at = readme
        .find("the apply action\noutputs `outcome` and `run_id`")
        .expect("the apply outputs paragraph");
    let para = &readme[at..at + readme[at..].find("\n\n").expect("ends")];
    for needle in ["`not_started`", "`not_finished`", "`--rollback-run`"] {
        assert!(para.contains(needle), "the README lacks {needle}: {para}");
    }
    // The rehearse action splits its headline the same way.
    let rehearse = repo_file(REHEARSE_ACTION);
    assert!(rehearse.contains("const started = startedBy('.rehearse-start');"));
    for needle in [
        "did not start (not_started)",
        "did not finish (not_finished)",
    ] {
        assert!(rehearse.contains(needle), "{needle}");
    }
}

/// The rehearse action's `not_started` headline does not say that no gateway
/// was written when the tagDelete install ran first: `webdev deploy` can
/// succeed and the status read after it fail, which skips the rehearsal with
/// the rehearsal gateway already changed. The report reads the install step's
/// outcome and says so; the production gateway is never written either way.
#[test]
fn rehearse_not_started_names_the_tag_delete_install() {
    let text = repo_file(REHEARSE_ACTION);
    let steps = steps_of(&text);
    let report = step_named(&steps, "Report rehearsal");
    for line in [
        "IGN_TAG_DELETE_OUTCOME: ${{ steps.tag_delete.outcome }}",
        "IGN_TAG_DELETE_ENABLED: ${{ steps.tag_delete.outputs.enabled }}",
    ] {
        assert!(report.contains(line), "the report lacks {line}");
    }
    let headline = report
        .lines()
        .find(|l| l.contains("did not start (not_started)"))
        .expect("the not_started headline");
    assert!(!headline.contains("no gateway was written"), "{headline}");
    assert!(
        headline.contains("the production gateway was not written"),
        "{headline}"
    );
    assert!(
        report.contains("the tagDelete install may already have changed the rehearsal gateway"),
        "{report}"
    );
    // A cancelled install may have written before it was stopped: only a
    // successful install that installed nothing, or a skipped one, is clean.
    let touched = report
        .lines()
        .find(|l| l.contains("const tdTouched = "))
        .expect("the tdTouched rule");
    for outcome in ["'failure'", "'cancelled'"] {
        assert!(
            touched.contains(&format!("tdOutcome === {outcome}")),
            "{outcome}: {touched}"
        );
    }
    assert!(
        touched.contains("(tdOutcome === 'success' && str(env.IGN_TAG_DELETE_ENABLED) === 'true')"),
        "{touched}"
    );
}

/// The four deploy-projects actions, as `(path, text)`.
fn all_project_actions() -> [(&'static str, String); 4] {
    [
        (CHECK_ACTION, repo_file(CHECK_ACTION)),
        (APPLY_ACTION, repo_file(APPLY_ACTION)),
        (REHEARSE_ACTION, repo_file(REHEARSE_ACTION)),
        (ROLLBACK_ACTION, repo_file(ROLLBACK_ACTION)),
    ]
}

/// Whether a `uses:` line names its action by a full 40 lowercase hex commit
/// with the release it is in as a `# vX.Y.Z` comment.
fn uses_is_pinned(line: &str) -> bool {
    let Some(rest) = line.trim().trim_start_matches("- ").strip_prefix("uses: ") else {
        return false;
    };
    let Some((name, rest)) = rest.split_once('@') else {
        return false;
    };
    let Some((sha, version)) = rest.split_once(" # v") else {
        return false;
    };
    let parts: Vec<&str> = version.split('.').collect();
    name.split('/').count() == 2
        && sha.len() == 40
        && sha
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && parts.len() == 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

/// M1: every `uses:` of the four actions names its action by a full 40 hex
/// commit, with the release it is in as a `# vX.Y.Z` comment; a tag or a
/// branch, which can be moved under the pipeline, is refused.
#[test]
fn actions_pin_every_uses_by_commit() {
    assert!(uses_is_pinned(
        "      uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1"
    ));
    for bad in [
        "      uses: actions/checkout@v7",
        "      uses: actions/checkout@main",
        "      uses: actions/checkout@3d3c42e # v7.0.1",
        "      uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1",
        "      uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7",
        "      uses: actions/checkout@3D3C42E5AAC5BA805825DA76410C181273BA90B1 # v7.0.1",
    ] {
        assert!(!uses_is_pinned(bad), "{bad}");
    }
    for (path, text) in all_project_actions() {
        let uses: Vec<&str> = text
            .lines()
            .filter(|l| {
                let t = l.trim_start().trim_start_matches("- ");
                t.starts_with("uses:")
            })
            .collect();
        assert!(!uses.is_empty(), "{path}: no uses: found");
        for line in uses {
            assert!(uses_is_pinned(line), "{path}: not pinned by commit: {line}");
        }
    }
}

/// T2: `targets-repository` has no default in any action or in the reusable
/// workflow: the caller names the repository that holds its targets.
#[test]
fn targets_repository_is_required_everywhere() {
    for (path, text) in all_project_actions() {
        assert_eq!(
            input_contract(&text, "targets-repository"),
            ["required: true"],
            "{path}"
        );
    }
    let workflow = repo_file(".github/workflows/deploy-projects.yml");
    let at = workflow
        .find("\n      targets-repository:\n")
        .expect("the workflow input");
    let block: Vec<&str> = workflow[at + 1..]
        .lines()
        .skip(1)
        .take_while(|l| l.starts_with("        "))
        .collect();
    assert!(
        block.iter().any(|l| l.trim() == "required: true"),
        "{block:?}"
    );
    assert!(
        !block.iter().any(|l| l.trim().starts_with("default:")),
        "{block:?}"
    );
    let readme = repo_file("README.md");
    for row in [
        "| `targets-repository`, `targets-ref`, `targets-dir` | no |",
        "| `repo-dir`, `targets-repository`, `targets-dir` | no |",
        "| `repo-dir`, `targets-repository`, `targets-ref`, `targets-dir` | no |",
    ] {
        assert!(
            !readme.contains(row),
            "the README still calls it optional: {row}"
        );
    }
    assert!(readme.contains("| `targets-repository` | yes | |"));
}

/// T2: a value in a summary table cell is a code span whose `|` is escaped,
/// so a gateway string cannot add a cell; outside a table `code()` keeps `|`
/// as it is, where an escape would be printed.
#[cfg(unix)]
#[test]
fn table_cells_escape_the_pipe_and_code_spans_do_not() {
    let cells = shared_block(&repo_file(APPLY_ACTION), "summary-cells");
    for (path, text) in all_project_actions() {
        assert_eq!(shared_block(&text, "summary-cells"), cells, "{path}");
        assert!(
            text.contains("lines.push('| ' + k + ' | ' + (str(v) === '' ? '' : cell(v)) + ' |');"),
            "{path}: the facts table uses cell()"
        );
        let code_at = text
            .find("const code = (v) =>")
            .unwrap_or_else(|| panic!("{path}: code()"));
        let code_line = text[code_at..].lines().next().unwrap_or_default();
        let js = format!(
            "const str = (v) => (v === undefined || v === null ? '' : String(v));\n{code_line}\n{cells}\n\
             console.log(JSON.stringify([code('a|b`c'), cell('a|b`c'), flatLine('a\\n## b\\r\\n- c')]));"
        );
        let out = std::process::Command::new("node")
            .arg("-e")
            .arg(&js)
            .output()
            .expect("node");
        let v: Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|_| panic!("{path}: {}", String::from_utf8_lossy(&out.stderr)));
        assert_eq!(v, json!(["`a|b'c`", "`a\\|b'c`", "a ## b - c"]), "{path}");
    }
}

/// T3: ign's warnings land in the summary flattened to one line inside a code
/// span, so gateway text cannot form markdown; the rollback action's recovery
/// fence starts on a line of its own; the fallback artifact names keep the
/// suffix.
#[test]
fn summaries_flatten_warnings_and_fence_on_their_own_line() {
    for (path, text) in all_project_actions() {
        assert!(
            !text.contains("lines.push('- ' + str(w)"),
            "{path}: a raw warning"
        );
        assert!(
            text.contains("lines.push('- ' + code(flatLine(w)));"),
            "{path}: the warning list"
        );
    }
    let rollback = repo_file(ROLLBACK_ACTION);
    assert!(
        !rollback.contains("'Recovery: ' + fence("),
        "a fence mid-line"
    );
    assert!(
        rollback.contains("lines.push('Recovery:', '', fence(r.recovery), '');"),
        "the recovery fence"
    );
    for (path, prefix) in [
        (ROLLBACK_ACTION, "ign-rollback-"),
        (APPLY_ACTION, "ign-deploy-projects-"),
    ] {
        let text = repo_file(path);
        let line = text
            .lines()
            .find(|l| {
                l.trim_start()
                    .starts_with("IGN_ARTIFACT: ${{ steps.artifact.outputs.name ||")
            })
            .unwrap_or_else(|| panic!("{path}: the fallback name"));
        assert!(
            line.contains(&format!("format('{prefix}{{0}}{{1}}-{{2}}-{{3}}'"))
                && line.contains(
                    "inputs.artifact-suffix != '' && format('-{0}', inputs.artifact-suffix) || ''"
                ),
            "{path}: {line}"
        );
    }
}

/// T1: the apply action's symlink guard on the rehearsal artifact fails
/// closed: a relative path that starts with `-` is read as `./-...`, not as a
/// find expression (BSD find takes no `--`), and a find that fails stops the
/// job.
#[cfg(unix)]
#[test]
fn apply_action_symlink_guard_fails_closed() {
    let text = repo_file(APPLY_ACTION);
    let run = run_block(step_named(&steps_of(&text), "Run ign deploy projects")).expect("a script");
    let from = run
        .find("art_src=\"$IGN_REHEARSAL_ARTIFACT\"")
        .expect("the copy branch");
    let to = run[from..]
        .find("ign_dir=\"$repo/.ign\"")
        .expect("the guard ends before the copy")
        + from;
    let guard: String = run[from..to]
        .lines()
        .map(|l| l.trim_start())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(guard.contains("-*) art_src=\"./$art_src\" ;;"), "{guard}");
    assert!(
        guard.contains("if ! odd=\"$(find \"$art_src/deploy\" ! -type d ! -type f -print)\"; then"),
        "{guard}"
    );
    let script = format!(
        "set -uo pipefail\nfail() {{ echo \"::error::$*\"; exit 1; }}\nRUNNER_OS=Linux\n{guard}\necho passed\n"
    );
    let run_guard_with = |dir: &Path, path: Option<std::ffi::OsString>| {
        let mut cmd = std::process::Command::new("bash");
        cmd.arg("-c")
            .arg(&script)
            .current_dir(dir)
            .env("IGN_REHEARSAL_ARTIFACT", "-art")
            .env("IGN_REHEARSAL_ID", "20261015T142233Z-a1b2c3");
        if let Some(path) = path {
            cmd.env("PATH", path);
        }
        cmd.output().expect("bash")
    };
    let run_guard = |dir: &Path| run_guard_with(dir, None);
    let dir = tempfile::tempdir().expect("tempdir");
    let rehearsals = dir.path().join("-art/deploy/gw/rehearsals");
    std::fs::create_dir_all(&rehearsals).expect("mkdir");
    std::fs::write(rehearsals.join("20261015T142233Z-a1b2c3.json"), "{}").expect("record");
    let out = run_guard(dir.path());
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("passed"),
        "a clean tree passes: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let link = dir.path().join("-art/deploy/gw/link");
    std::os::unix::fs::symlink("/etc", &link).expect("symlink");
    let out = run_guard(dir.path());
    assert!(
        !out.status.success(),
        "a symlink below a dash-leading path is refused"
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("symlink"));
    std::fs::remove_file(&link).expect("rm");
    // a find that exits non-zero stops the job; a stub find on PATH fails
    // whatever the test's privileges (mode 000 does not stop root)
    use std::os::unix::fs::PermissionsExt;
    let bin = tempfile::tempdir().expect("tempdir");
    let stub = bin.path().join("find");
    std::fs::write(&stub, "#!/bin/sh\necho 'find: stub failure' >&2\nexit 1\n").expect("stub");
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let mut path = std::ffi::OsString::from(bin.path());
    if let Some(rest) = std::env::var_os("PATH") {
        path.push(":");
        path.push(rest);
    }
    let out = run_guard_with(dir.path(), Some(path));
    assert!(!out.status.success(), "a failed find is refused");
    assert!(String::from_utf8_lossy(&out.stdout).contains("could not list"));
}

/// Every action's gateway URLs carry the profile's token: each takes https, or
/// plain http only to a loopback host (localhost, 127.0.0.0/8, [::1]), with
/// the same `url_ok`, before any config is written. The README says so.
#[cfg(unix)]
#[test]
fn actions_refuse_cleartext_http_to_a_remote_gateway() {
    let url_ok = shared_block(&repo_file(APPLY_ACTION), "url-ok");
    for (path, text) in all_project_actions() {
        assert_eq!(shared_block(&text, "url-ok"), url_ok, "{path}");
    }
    for (url, ok) in [
        ("https://gateway.example.com:8043", true),
        ("https://gateway.example.com", true),
        ("http://gateway.example.com:8088", false),
        ("http://10.0.0.5:8088", false),
        ("http://localhost:8088", true),
        ("http://LOCALHOST", true),
        ("http://127.0.0.1:8088/", true),
        ("http://127.1.2.3", true),
        ("http://[::1]:8088", true),
        ("http://[0:0:0:0:0:0:0:1]:8088", true),
        ("http://[0::1]", true),
        ("http://[0000::0001]:8088", true),
        ("http://127.1:8088", true),
        ("http://127.0.1", true),
        ("http://127", false),
        ("http://[::2]", false),
        ("http://[1::1]", false),
        ("http://[::ffff:127.0.0.1]", false),
        ("http://0177.0.0.1", false),
        ("http://0x7f.0.0.1", false),
        ("http://127.0.0.1.5", false),
        ("http://127.0.0.1.example.com", false),
        ("http://localhost.example.com", false),
        ("http://user@localhost", false),
        ("ftp://localhost", false),
        ("https://gateway.example.com/a b", false),
        ("https://gateway.example.com/\"", false),
    ] {
        let out = std::process::Command::new("bash")
            .arg("-c")
            .arg(format!(
                "set -euo pipefail\n{url_ok}\nif url_ok \"$1\"; then echo yes; else echo no; fi"
            ))
            .arg("url_ok")
            .arg(url)
            .output()
            .expect("bash");
        let got = String::from_utf8_lossy(&out.stdout).trim().to_string();
        assert_eq!(got, if ok { "yes" } else { "no" }, "{url}");
    }
    let readme = repo_file("README.md");
    assert!(
        readme.contains("A gateway URL given to any of the four actions, or to the `deploy-plan` and\n`deploy-apply` workflows, must be `https`"),
        "the README states the transport rule"
    );
}

/// The deploy-plan and deploy-apply workflows write the same config as the
/// actions, so they hold gateway URLs to the same transport rule: their
/// `write-config` and `url-ok` blocks match the apply action's line for line
/// (indentation aside). The deploy-apply stage step reads no listing through
/// process substitution, where a failed find would go unnoticed.
#[test]
fn workflows_hold_gateway_urls_to_the_actions_rule() {
    let dedent = |block: String| -> Vec<String> {
        block.lines().map(|l| l.trim_start().to_string()).collect()
    };
    let action = repo_file(APPLY_ACTION);
    for path in [
        ".github/workflows/deploy-plan.yml",
        ".github/workflows/deploy-apply.yml",
    ] {
        let text = repo_file(path);
        for name in ["url-ok", "write-config"] {
            assert_eq!(
                dedent(shared_block(&text, name)),
                dedent(shared_block(&action, name)),
                "{path}: shared:{name}"
            );
        }
    }
    let apply = repo_file(".github/workflows/deploy-apply.yml");
    let at = apply.find("# >>> body:stage").expect("the stage body");
    let end = apply.find("# <<< body:stage").expect("its end");
    assert!(
        !apply[at..end].contains("<(find"),
        "the stage step lists through a file, not process substitution"
    );
}

/// The deploy-apply workflow runs ign with the apply action's environment
/// block (the tagDelete caller pair is never taken from the runner, 26-REVIEW
/// IN-04), and the deploy-plan workflow with the same block. Its stage step
/// trusts the start marker only when this run's run step wrote it, with the
/// apply action's trust-marker block and the run step's nonce and outcome.
#[test]
fn deploy_workflows_keep_the_apply_actions_env_and_trust_marker() {
    let dedent = |block: String| -> Vec<String> {
        block.lines().map(|l| l.trim_start().to_string()).collect()
    };
    let action = repo_file(APPLY_ACTION);
    for path in [
        ".github/workflows/deploy-plan.yml",
        ".github/workflows/deploy-apply.yml",
    ] {
        assert_eq!(
            dedent(shared_block(&repo_file(path), "ign-env")),
            dedent(shared_block(&action, "ign-env")),
            "{path}: shared:ign-env"
        );
    }
    let apply = repo_file(".github/workflows/deploy-apply.yml");
    assert_eq!(
        dedent(shared_block(&apply, "trust-marker")),
        dedent(shared_block(&action, "trust-marker")),
        "deploy-apply.yml: shared:trust-marker"
    );
    let steps = steps_of(&apply);
    let stage = step_named(&steps, "Stage deploy records");
    assert!(
        stage.contains("IGN_STATE_NONCE: ${{ steps.run.outputs.nonce }}")
            && stage.contains("IGN_RUN_OUTCOME: ${{ steps.run.outcome }}"),
        "the stage step reads the run step's nonce and outcome: {stage}"
    );
    assert!(
        !run_block(step_named(&steps, "Run ign deploy apply"))
            .expect("a script")
            .contains("touch \"$out/.apply-start\""),
        "the run step writes its nonce into the marker, not an empty file"
    );
}

/// A start marker that this run's run step did not write (another nonce, or
/// a skipped run step) never makes the run directories below it this run's:
/// the deploy-apply workflow's stage step stages none of them.
#[cfg(unix)]
#[test]
fn deploy_apply_workflow_stage_ignores_a_marker_it_did_not_write() {
    let id = "20261015T142233Z-a1b2c3";
    let apply = repo_file(".github/workflows/deploy-apply.yml");
    let script =
        run_block(step_named(&steps_of(&apply), "Stage deploy records")).expect("a script");
    for (marker_nonce, outcome, staged) in [
        (NONCE, "success", true),
        ("another-run", "success", false),
        (NONCE, "skipped", false),
    ] {
        let dir = tempfile::tempdir().expect("tempdir");
        let out_dir = dir.path().join("ign-out");
        std::fs::create_dir_all(&out_dir).expect("mkdir");
        let marker = out_dir.join(".apply-start");
        std::fs::write(&marker, format!("{marker_nonce}\n")).expect("marker");
        let touched = std::process::Command::new("touch")
            .args(["-t", "202001010000"])
            .arg(&marker)
            .status()
            .expect("touch");
        assert!(touched.success());
        let run = dir.path().join("sub/.ign/deploy/gw").join(id);
        std::fs::create_dir_all(&run).expect("mkdir");
        std::fs::write(run.join("run.json"), "{}").expect("run.json");
        let done = std::process::Command::new("bash")
            .arg("-c")
            .arg(&script)
            .current_dir(dir.path())
            .env("RUNNER_TEMP", dir.path())
            .env("RUNNER_OS", "Linux")
            .env("IGN_REPO_DIR", "sub")
            .env("IGN_STATE_NONCE", NONCE)
            .env("IGN_RUN_OUTCOME", outcome)
            .output()
            .expect("bash");
        let log = format!(
            "{}{}",
            String::from_utf8_lossy(&done.stdout),
            String::from_utf8_lossy(&done.stderr)
        );
        assert!(done.status.success(), "{marker_nonce}/{outcome}: {log}");
        assert_eq!(
            dir.path()
                .join("ign-artifacts/gw")
                .join(id)
                .join("run.json")
                .exists(),
            staged,
            "{marker_nonce}/{outcome}: {log}"
        );
    }
}

/// The apply's first step clears ign-out and ign-artifacts below RUNNER_TEMP,
/// where the rehearse action stages its artifact. A rehearsal-artifact at or
/// below either is refused with that reason before the reset runs, so the
/// artifact is still there to copy elsewhere, also when the rehearsal id is
/// missing; one elsewhere below RUNNER_TEMP passes untouched. A refused first
/// step skips the stage step (which clears ign-artifacts) and so the upload.
#[cfg(unix)]
#[test]
fn apply_action_refuses_a_rehearsal_artifact_its_reset_clears() {
    let text = repo_file(APPLY_ACTION);
    let script = run_block(steps_of(&text).first().expect("a first step")).expect("a script");
    let id = "20261015T142233Z-a1b2c3";
    let steps = steps_of(&text);
    assert!(
        step_named(&steps, "Stage deploy records")
            .contains("if: always() && steps.state.outcome == 'success'"),
        "a refused first step skips the stage step"
    );
    assert!(
        step_named(&steps, "Upload deploy records")
            .contains("if: always() && steps.stage.outcome == 'success'"),
        "only a staged artifact is uploaded"
    );
    let run_state = |dir: &Path, artifact: &str, with_id: bool| {
        let output = dir.join("github_output");
        std::fs::write(&output, "").expect("output");
        let mut cmd = std::process::Command::new("bash");
        cmd.arg("-c")
            .arg(&script)
            .current_dir(dir)
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("RUNNER_TEMP", dir)
            .env("RUNNER_OS", "Linux")
            .env("GITHUB_OUTPUT", &output)
            .env("GITHUB_RUN_ID", "4242")
            .env("GITHUB_RUN_ATTEMPT", "1")
            .env("IGN_ARTIFACT_SHA256", "a".repeat(64))
            .env("IGN_CHECKED_TARGETS_SHA", "b".repeat(40))
            .env("IGN_MASTER_TOKEN", "t")
            .env("IGN_ALLOW_DOWNGRADE", "false")
            .env("IGN_REHEARSAL_ID", if with_id { id } else { "" })
            .env("IGN_REHEARSAL_ARTIFACT", artifact);
        for var in [
            "IGN_TAGS_SHA256",
            "IGN_BACKUP_PROFILE",
            "IGN_BACKUP_URL",
            "IGN_BACKUP_TOKEN",
            "IGN_SSH_KEY",
            "IGN_SSH_KEY_ENV",
            "IGN_PROJECT_REF",
        ] {
            cmd.env(var, "");
        }
        cmd.output().expect("bash")
    };
    for (rel, refused, with_id) in [
        ("ign-artifacts", true, true),
        ("ign-out/sub", true, true),
        ("ign-artifacts", true, false),
        ("rehearsal", false, true),
    ] {
        let dir = tempfile::tempdir().expect("tempdir");
        let record = dir.path().join(rel).join("deploy/gw/rehearsals");
        std::fs::create_dir_all(&record).expect("mkdir");
        std::fs::write(record.join(format!("{id}.json")), "{}").expect("record");
        let artifact = dir.path().join(rel);
        let out = run_state(dir.path(), artifact.to_str().expect("utf-8"), with_id);
        let log = String::from_utf8_lossy(&out.stdout).to_string();
        if refused {
            assert!(!out.status.success(), "{rel}: {log}");
            assert!(log.contains("clears"), "{rel}: {log}");
            assert!(
                record.join(format!("{id}.json")).exists(),
                "{rel}: the refusal leaves the artifact in place"
            );
        } else {
            assert!(out.status.success(), "{rel}: {log}");
            assert!(record.join(format!("{id}.json")).exists(), "{rel}");
        }
    }
}

/// Security fix: the copy into the project repo's `.ign/deploy` refuses a
/// symlink (or any entry that is not a plain file or directory) already in
/// that tree, so a link committed to the project repo cannot carry the copy
/// outside it. A failed listing stops the job too.
#[cfg(unix)]
#[test]
fn apply_action_refuses_a_symlink_in_the_repos_deploy_tree() {
    let text = repo_file(APPLY_ACTION);
    let run = run_block(step_named(&steps_of(&text), "Run ign deploy projects")).expect("a script");
    let from = run.find("ign_dir=\"$repo/.ign\"").expect("the copy");
    let to = run[from..]
        .find("rehearsal_args=(--rehearsal")
        .expect("the copy ends")
        + from;
    let copy: String = run[from..to]
        .lines()
        .map(|l| l.trim_start())
        .collect::<Vec<_>>()
        .join("\n");
    let script = format!(
        "set -uo pipefail\nfail() {{ echo \"::error::$*\"; exit 1; }}\nrepo=project\nart_src=art\n{copy}\necho copied\n"
    );
    let id = "20261015T142233Z-a1b2c3";
    let run_copy = |dir: &Path, path: Option<std::ffi::OsString>| {
        let mut cmd = std::process::Command::new("bash");
        cmd.arg("-c").arg(&script).current_dir(dir);
        if let Some(path) = path {
            cmd.env("PATH", path);
        }
        cmd.output().expect("bash")
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let art = dir.path().join("art/deploy/gw/rehearsals");
    std::fs::create_dir_all(&art).expect("mkdir");
    std::fs::write(art.join(format!("{id}.json")), "{\"record\":1}").expect("record");
    let rehearsals = dir.path().join("project/.ign/deploy/gw/rehearsals");
    std::fs::create_dir_all(&rehearsals).expect("mkdir");
    let outside = dir.path().join("outside.txt");
    std::fs::write(&outside, "untouched").expect("outside");
    std::os::unix::fs::symlink(&outside, rehearsals.join(format!("{id}.json"))).expect("symlink");
    let out = run_copy(dir.path(), None);
    let log = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !out.status.success(),
        "a symlink in the repo's tree is refused: {log}"
    );
    assert!(log.contains("symlink"), "{log}");
    assert_eq!(
        std::fs::read_to_string(&outside).expect("outside"),
        "untouched",
        "nothing was written through the link"
    );
    std::fs::remove_file(rehearsals.join(format!("{id}.json"))).expect("rm");
    let out = run_copy(dir.path(), None);
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("copied"),
        "a clean tree is copied: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(rehearsals.join(format!("{id}.json"))).expect("copied"),
        "{\"record\":1}"
    );
    use std::os::unix::fs::PermissionsExt;
    let bin = tempfile::tempdir().expect("tempdir");
    let stub = bin.path().join("find");
    std::fs::write(&stub, "#!/bin/sh\necho 'find: stub failure' >&2\nexit 1\n").expect("stub");
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let mut path = std::ffi::OsString::from(bin.path());
    if let Some(rest) = std::env::var_os("PATH") {
        path.push(":");
        path.push(rest);
    }
    let out = run_copy(dir.path(), Some(path));
    assert!(!out.status.success(), "a failed find is refused");
    assert!(String::from_utf8_lossy(&out.stdout).contains("could not list"));
}

/// T3b: the rollback action's `release` input says what it is when
/// `project-ref` is set; no verify-project step repeats the first step's
/// 40-hex check; and the README says that a non-tag caller of
/// `deploy-projects.yml` deploys the commit that triggered it.
#[test]
fn rollback_release_and_project_ref_docs_are_current() {
    let rollback = repo_file(ROLLBACK_ACTION);
    let block = action_input_block(&rollback, "release");
    assert!(block.contains("project-ref"), "{block}");
    assert!(!rollback.contains("'release checked out'"));
    for (path, text) in all_project_actions() {
        let step = step_named(&steps_of(&text), "Verify project commit").to_string();
        assert!(
            !step.contains("{40}"),
            "{path}: a second 40-hex check: {step}"
        );
    }
    let readme = repo_file("README.md");
    assert!(
        readme.contains("has no `project-ref` input")
            && readme.contains("deploys the commit that triggered it"),
        "the README note on the reusable workflow"
    );
}

/// The rehearse action's tagDelete inputs, all optional and empty by default.
const TAG_DELETE_INPUTS: [&str; 5] = [
    "tag-delete-user",
    "tag-delete-password",
    "tag-delete-repo",
    "tag-delete-user-source",
    "tag-delete-role",
];

/// The name of the rehearse action's tagDelete install step.
const TAG_DELETE_STEP: &str = "Install the rehearsal gateway's tagDelete route";

/// What one run of the tagDelete install step did: its exit status, its
/// output, what it wrote to GITHUB_OUTPUT, and the calls the fake ign saw
/// (one line of args, then the IGNITION_ variables it was given, per call).
#[cfg(unix)]
struct TagDeleteStepRun {
    ok: bool,
    log: String,
    output: String,
    calls: String,
}

/// Run the rehearse action's tagDelete step with bash against a fake ign
/// that records its calls and answers `webdev status` with `status_body`.
#[cfg(unix)]
fn run_tag_delete_step(inputs: &[(&str, &str)], status_body: &str) -> TagDeleteStepRun {
    run_tag_delete_step_with(inputs, status_body, false)
}

/// [`run_tag_delete_step`], with the fake ign refusing the rehearsal's
/// safety checks (`deploy projects --rehearse --check`) when `guard_refuses`.
#[cfg(unix)]
fn run_tag_delete_step_with(
    inputs: &[(&str, &str)],
    status_body: &str,
    guard_refuses: bool,
) -> TagDeleteStepRun {
    let text = repo_file(REHEARSE_ACTION);
    let script = run_block(step_named(&steps_of(&text), TAG_DELETE_STEP)).expect("a script");
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("project/sub")).expect("mkdir");
    std::fs::create_dir_all(dir.path().join("targets/targets")).expect("mkdir");
    let calls = dir.path().join("calls");
    let status = dir.path().join("status.json");
    std::fs::write(&status, status_body).expect("status body");
    let fake = dir.path().join("ign");
    std::fs::write(
        &fake,
        format!(
            "#!/usr/bin/env bash\n\
             printf 'ARGS %s\\n' \"$*\" >> '{calls}'\n\
             env | grep '^IGNITION_' | sort >> '{calls}'\n\
             case \"$*\" in *'webdev status'*) cat '{status}' ;; \
             *'--rehearse'*) if [ {refuse} = yes ]; then echo '{{\"ok\":false,\"error\":{{\"code\":\"rehearsal_target_invalid\"}}}}' >&2; exit 2; fi; echo '{{\"ok\":true}}' ;; \
             *) echo '{{\"ok\":true}}' ;; esac\n",
            calls = calls.display(),
            status = status.display(),
            refuse = if guard_refuses { "yes" } else { "no" }
        ),
    )
    .expect("fake ign");
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let output = dir.path().join("github_output");
    std::fs::write(&output, "").expect("output");
    let mut cmd = std::process::Command::new("bash");
    cmd.arg("-c")
        .arg(&script)
        .current_dir(dir.path())
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", dir.path())
        .env("RUNNER_TEMP", dir.path())
        .env("RUNNER_OS", "Linux")
        .env("GITHUB_OUTPUT", &output)
        .env("IGN_BIN", &fake)
        .env("IGN_REPO_DIR", "sub")
        .env("IGN_ENV", "prod")
        .env("IGN_RELEASE", "v1.0.0")
        .env("IGN_REHEARSAL_ENV", "rig")
        .env("IGN_TARGETS_DIR", dir.path().join("targets"))
        .env("IGN_MASTER_TOKEN", "check-token")
        .env("IGN_MASTER_PROFILE", "prod")
        .env("IGN_REHEARSAL_PROFILE", "rig-a")
        .env("IGN_REHEARSAL_URL", "https://rehearsal.example.com:8043")
        .env("IGN_REHEARSAL_SSL_VERIFY", "true")
        .env("IGN_REHEARSAL_TOKEN", "rig-token")
        // the runner's own environment: never passed on
        .env("IGNITION_TAG_DELETE_USER_PROD", "runner-user")
        .env("IGNITION_TAG_DELETE_PASSWORD_PROD", "runner-pass")
        .env("IGNITION_TOKEN_PROD", "runner-token");
    for name in TAG_DELETE_INPUTS {
        let var = format!("IGN_{}", name.to_uppercase().replace('-', "_"));
        cmd.env(&var, "");
    }
    for (name, value) in inputs {
        let var = format!("IGN_{}", name.to_uppercase().replace('-', "_"));
        cmd.env(var, value);
    }
    let done = cmd.output().expect("bash");
    TagDeleteStepRun {
        ok: done.status.success(),
        log: format!(
            "{}{}",
            String::from_utf8_lossy(&done.stdout),
            String::from_utf8_lossy(&done.stderr)
        ),
        output: std::fs::read_to_string(&output).unwrap_or_default(),
        calls: std::fs::read_to_string(&calls).unwrap_or_default(),
    }
}

/// tagDelete on the rehearsal gateway: the rehearse action declares the five
/// inputs, all optional and empty; the install step sits between the config
/// and the rehearsal and always runs; the README documents each input.
#[test]
fn rehearse_action_declares_the_tag_delete_inputs() {
    let text = repo_file(REHEARSE_ACTION);
    for name in TAG_DELETE_INPUTS {
        assert_eq!(
            input_contract(&text, name),
            ["required: false", "default: ''"],
            "{name}"
        );
    }
    let steps = steps_of(&text);
    let index = |name: &str| {
        steps
            .iter()
            .position(|step| step.contains(&format!("- name: {name}\n")))
            .unwrap_or_else(|| panic!("no step {name}"))
    };
    let step = index(TAG_DELETE_STEP);
    assert!(index("Write ign config") < step && step < index("Run ign deploy projects --rehearse"));
    let body = steps[step].clone();
    assert!(body.contains("id: tag_delete"), "{body}");
    assert!(!body.contains("    if:"), "the step always runs: {body}");
    for (var, input) in [
        ("IGN_TAG_DELETE_USER", "tag-delete-user"),
        ("IGN_TAG_DELETE_PASSWORD", "tag-delete-password"),
        ("IGN_TAG_DELETE_REPO", "tag-delete-repo"),
        ("IGN_TAG_DELETE_USER_SOURCE", "tag-delete-user-source"),
        ("IGN_TAG_DELETE_ROLE", "tag-delete-role"),
        ("IGN_REHEARSAL_PROFILE", "rehearsal-profile"),
        ("IGN_REHEARSAL_URL", "rehearsal-url"),
        ("IGN_REHEARSAL_SSL_VERIFY", "rehearsal-ssl-verify"),
        ("IGN_REHEARSAL_TOKEN", "rehearsal-token"),
    ] {
        assert!(
            body.contains(&format!("{var}: ${{{{ inputs.{input} }}}}")),
            "{var}"
        );
    }
    let readme = repo_file("README.md");
    let at = readme
        .find("Inputs of the `deploy-projects-rehearse` action")
        .expect("the rehearse table");
    let table = &readme[at..at + readme[at..].find("\n\n\n").unwrap_or(readme.len() - at)];
    for name in TAG_DELETE_INPUTS {
        assert!(
            table.contains(&format!("`{name}`")),
            "the README lacks {name}"
        );
    }
}

/// Without the tagDelete inputs nothing changes: no ign call, enabled=false.
/// A half pair or a stray tagDelete input stops the job before ign runs.
#[cfg(unix)]
#[test]
fn rehearse_tag_delete_step_is_inert_without_its_inputs() {
    let run = run_tag_delete_step(&[], "");
    assert!(run.ok, "{}", run.log);
    assert_eq!(run.output, "enabled=false\n");
    assert_eq!(run.calls, "", "ign was not run");
    for inputs in [
        vec![("tag-delete-role", "Deployer")],
        vec![("tag-delete-user-source", "default")],
        vec![("tag-delete-repo", "project")],
        vec![("tag-delete-user", "deployer")],
        vec![("tag-delete-password", "Pw-fake-Z9")],
        vec![
            ("tag-delete-user", "deployer"),
            ("tag-delete-password", "Pw-fake-Z9"),
            ("tag-delete-role", "Deployer"),
        ],
        vec![
            ("tag-delete-user", "deployer"),
            ("tag-delete-password", "Pw-fake-Z9"),
            ("tag-delete-user-source", "default"),
            ("tag-delete-role", "Bad;Role"),
        ],
        vec![
            ("tag-delete-user", "deployer"),
            ("tag-delete-password", "Pw-fake-Z9"),
            ("tag-delete-user-source", "default"),
            ("tag-delete-role", "Deployer"),
            ("tag-delete-repo", "../outside"),
        ],
        vec![
            ("tag-delete-user", "deployer"),
            ("tag-delete-password", "Pw-fake-Z9"),
            ("tag-delete-user-source", "default"),
            ("tag-delete-role", "Deployer"),
            ("tag-delete-repo", "-x"),
        ],
    ] {
        let run = run_tag_delete_step(&inputs, "");
        assert!(!run.ok, "{inputs:?} must refuse");
        assert_eq!(run.calls, "", "{inputs:?}: ign was not run");
        assert!(
            !run.log
                .lines()
                .any(|l| l.contains("Pw-fake-Z9") && !l.starts_with("::add-mask::")),
            "{inputs:?}: the password leaked"
        );
    }
}

/// The full set installs the route on the rehearsal profile only, hands the
/// caller pair to ign under that profile's names alone (the runner's own
/// tagDelete and token variables never reach ign), and checks that
/// `ign webdev status` then shows tagDelete present.
#[cfg(unix)]
#[test]
fn rehearse_tag_delete_step_installs_on_the_rehearsal_profile_only() {
    let full = [
        ("tag-delete-user", "deployer"),
        ("tag-delete-password", "Pw-fake-Z9"),
        ("tag-delete-user-source", "default"),
        ("tag-delete-role", "Tag Deleter"),
    ];
    let present = r#"{"ok":true,"data":{"ok":true,"project":"ign-cli","routes":[{"deployed_version":"1.3.0","expected_version":"1.3.0","route":"tagDelete","status":"present"}]}}"#;
    let run = run_tag_delete_step(&full, present);
    assert!(run.ok, "{}", run.log);
    assert_eq!(run.output, "enabled=true\n");
    // one group per call: its ARGS line, then the IGNITION_ variables it saw
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    for line in run.calls.lines() {
        match line.strip_prefix("ARGS ") {
            Some(args) => groups.push((args.to_string(), Vec::new())),
            None => groups
                .last_mut()
                .expect("an ARGS line first")
                .1
                .push(line.to_string()),
        }
    }
    let targets = run.calls.lines().next().unwrap_or_default();
    let targets = targets
        .split(" --targets ")
        .nth(1)
        .and_then(|t| t.split(' ').next())
        .unwrap_or_default()
        .to_string();
    let args: Vec<&str> = groups.iter().map(|(a, _)| a.as_str()).collect();
    assert_eq!(
        args,
        [
            format!(
                "deploy projects --env prod --release v1.0.0 --repo project/sub --targets {targets} --rehearse rig --check --json"
            )
            .as_str(),
            "--profile rig-a webdev deploy --with-tag-delete --tag-delete-repo project/sub --tag-delete-user-source default --tag-delete-role Tag Deleter --json",
            "--profile rig-a webdev status --json",
        ],
        "the rehearsal's safety checks run before the install"
    );
    assert!(targets.ends_with("/targets"), "{targets}");
    // the checks read both gateways with the read-only check token and the
    // rehearsal token; no tagDelete pair rides them
    let guard_env = &groups[0].1;
    for want in [
        "IGNITION_TOKEN_PROD=check-token",
        "IGNITION_TOKEN_RIG_A=rig-token",
    ] {
        assert!(guard_env.iter().any(|l| l == want), "{want}: {guard_env:?}");
    }
    assert!(
        guard_env
            .iter()
            .all(|l| l.starts_with("IGNITION_TOKEN_PROD=check-token")
                || l.starts_with("IGNITION_TOKEN_RIG_A=")
                || l.starts_with("IGNITION_CLI_CONFIG=")),
        "the checks see the two tokens only: {guard_env:?}"
    );
    let env: Vec<&str> = groups[1..]
        .iter()
        .flat_map(|(_, env)| env.iter().map(String::as_str))
        .collect();
    for want in [
        "IGNITION_TAG_DELETE_PASSWORD_RIG_A=Pw-fake-Z9",
        "IGNITION_TAG_DELETE_USER_RIG_A=deployer",
        "IGNITION_TOKEN_RIG_A=rig-token",
    ] {
        assert!(env.contains(&want), "{want}: {env:?}");
    }
    assert!(
        env.iter()
            .all(|l| l.starts_with("IGNITION_TAG_DELETE_USER_RIG_A=")
                || l.starts_with("IGNITION_TAG_DELETE_PASSWORD_RIG_A=")
                || l.starts_with("IGNITION_TOKEN_RIG_A=")
                || l.starts_with("IGNITION_CLI_CONFIG=")),
        "only the rehearsal profile's variables: {env:?}"
    );
    let leaked: Vec<&str> = run
        .log
        .lines()
        .filter(|l| l.contains("Pw-fake-Z9") && !l.starts_with("::add-mask::"))
        .collect();
    assert!(leaked.is_empty(), "the password is printed: {leaked:?}");
    assert!(
        run.log.contains("::add-mask::Pw-fake-Z9"),
        "the password is masked"
    );

    // several repos, one per line
    let mut repos = full.to_vec();
    repos.push(("tag-delete-repo", "project\nproject/sub\n"));
    let run = run_tag_delete_step(&repos, present);
    assert!(run.ok, "{}", run.log);
    assert!(
        run.calls.contains(
            "--tag-delete-repo project --tag-delete-repo project/sub --tag-delete-user-source"
        ),
        "{}",
        run.calls
    );

    // status without a present tagDelete row stops the job
    for body in [
        r#"{"ok":true,"data":{"routes":[{"route":"tagDelete","status":"auth_gated"}]}}"#,
        r#"{"ok":true,"data":{"routes":[{"route":"tags","status":"present"}]}}"#,
    ] {
        let run = run_tag_delete_step(&full, body);
        assert!(!run.ok, "{body}");
    }
}

/// The rehearsal's safety checks run before the install: when ign refuses
/// the rehearsal target or its gateway, the step stops before webdev deploy,
/// so nothing is written to that gateway.
#[cfg(unix)]
#[test]
fn rehearse_tag_delete_step_checks_the_rehearsal_gateway_first() {
    let full = [
        ("tag-delete-user", "deployer"),
        ("tag-delete-password", "Pw-fake-Z9"),
        ("tag-delete-user-source", "default"),
        ("tag-delete-role", "Deployer"),
    ];
    let run = run_tag_delete_step_with(&full, "", true);
    assert!(!run.ok, "{}", run.log);
    let args: Vec<&str> = run
        .calls
        .lines()
        .filter(|l| l.starts_with("ARGS "))
        .collect();
    assert_eq!(args.len(), 1, "only the checks ran: {args:?}");
    assert!(args[0].contains("--rehearse rig --check"), "{args:?}");
    assert!(run.log.contains("rehearsal_target_invalid"), "{}", run.log);
    assert!(!run.output.contains("enabled=true"), "{}", run.output);
}

/// The transport rule ign holds the caller pair to: https, or http to a
/// loopback host; an unverified certificate only to a loopback host.
#[cfg(unix)]
#[test]
fn rehearse_tag_delete_step_refuses_an_unsafe_transport() {
    let full = [
        ("tag-delete-user", "deployer"),
        ("tag-delete-password", "Pw-fake-Z9"),
        ("tag-delete-user-source", "default"),
        ("tag-delete-role", "Deployer"),
    ];
    let present = r#"{"data":{"routes":[{"route":"tagDelete","status":"present"}]}}"#;
    let with = |url: &str, verify: &str| {
        let text = repo_file(REHEARSE_ACTION);
        let script = run_block(step_named(&steps_of(&text), TAG_DELETE_STEP)).expect("a script");
        // the transport check is the step's own, before ign runs
        let at = script
            .find("# >>> tag-delete-transport")
            .expect("the transport block");
        let end = script.find("# <<< tag-delete-transport").expect("its end");
        let block = &script[at..end];
        let out = std::process::Command::new("bash")
            .arg("-c")
            .arg(format!("set -euo pipefail\nfail() {{ echo \"::error::$*\"; exit 1; }}\n{block}\necho passed"))
            .env("IGN_REHEARSAL_URL", url)
            .env("IGN_REHEARSAL_SSL_VERIFY", verify)
            .output()
            .expect("bash");
        String::from_utf8_lossy(&out.stdout).contains("passed")
    };
    for (url, verify, ok) in [
        ("https://rehearsal.example.com:8043", "true", true),
        ("HTTPS://Rehearsal.Example.com", "true", true),
        ("https://rehearsal.example.com", "false", false),
        ("http://rehearsal.example.com:8088", "true", false),
        ("http://localhost:8088", "true", true),
        ("http://LOCALHOST", "true", true),
        ("http://127.0.0.1:8088/", "true", true),
        ("http://127.1.2.3", "true", true),
        ("http://[::1]:8088", "true", true),
        ("https://localhost:8043", "false", true),
        ("http://127.0.0.1.example.com", "true", false),
        ("http://localhost.example.com", "true", false),
        ("http://user@localhost", "true", false),
        ("ftp://localhost", "true", false),
    ] {
        assert_eq!(with(url, verify), ok, "{url} ssl_verify={verify}");
    }
    let _ = (full, present);
}

/// The rehearsal run gets the caller pair under the rehearsal profile's names
/// only when the install step installed the route; the production profile's
/// tagDelete variables are cleared as before and never set.
#[test]
fn rehearse_run_step_passes_the_pair_for_the_rehearsal_profile_only() {
    let text = repo_file(REHEARSE_ACTION);
    let steps = steps_of(&text);
    let run = step_named(&steps, "Run ign deploy projects --rehearse");
    for line in [
        "IGN_TAG_DELETE_ENABLED: ${{ steps.tag_delete.outputs.enabled }}",
        "IGN_TAG_DELETE_USER: ${{ inputs.tag-delete-user }}",
        "IGN_TAG_DELETE_PASSWORD: ${{ inputs.tag-delete-password }}",
    ] {
        assert!(run.contains(line), "{line}");
    }
    let code = code_of(&run_block(run).expect("a script"));
    let cleared = code
        .find("done < <(compgen -v IGNITION_TAG_DELETE_ || true)")
        .expect("the pair is cleared");
    let set = code
        .find("if [ \"${IGN_TAG_DELETE_ENABLED:-}\" = true ]; then")
        .expect("the pair is set");
    assert!(cleared < set, "cleared first, then set");
    for line in [
        "export \"IGNITION_TAG_DELETE_USER_$(upper \"$IGN_REHEARSAL_PROFILE\")=$IGN_TAG_DELETE_USER\"",
        "export \"IGNITION_TAG_DELETE_PASSWORD_$(upper \"$IGN_REHEARSAL_PROFILE\")=$IGN_TAG_DELETE_PASSWORD\"",
        "unset IGN_TAG_DELETE_USER IGN_TAG_DELETE_PASSWORD",
    ] {
        assert!(code.contains(line), "{line}");
    }
    assert!(!code.contains("IGNITION_TAG_DELETE_USER_$(upper \"$IGN_MASTER_PROFILE\")"));
    assert!(!code.contains("IGNITION_TAG_DELETE_PASSWORD_$(upper \"$IGN_MASTER_PROFILE\")"));
}

/// I5: the check, rehearse and apply actions take `allow-downgrade`, exactly
/// `true` or `false` and `false` by default, and pass `--allow-downgrade` to
/// ign only for `true`; anything else stops the job before ign runs. The
/// README documents the input for each.
#[test]
fn actions_pass_allow_downgrade() {
    let readme = repo_file("README.md");
    for (path, step_name) in [
        (CHECK_ACTION, "Run ign deploy projects --check"),
        (REHEARSE_ACTION, "Run ign deploy projects --rehearse"),
        (APPLY_ACTION, "Run ign deploy projects"),
    ] {
        let text = repo_file(path);
        assert_eq!(
            input_contract(&text, "allow-downgrade"),
            ["required: false", "default: 'false'"],
            "{path}"
        );
        let steps = steps_of(&text);
        let step = step_named(&steps, step_name);
        assert!(
            step.contains("IGN_ALLOW_DOWNGRADE: ${{ inputs.allow-downgrade }}"),
            "{path}: {step}"
        );
        let code = code_of(&run_block(step).expect("a script"));
        for line in [
            "downgrade_args=()",
            "case \"${IGN_ALLOW_DOWNGRADE:-}\" in",
            "true) downgrade_args=(--allow-downgrade) ;;",
            "false) ;;",
            "*) fail \"allow-downgrade must be exactly true or false\" ;;",
        ] {
            assert!(code.contains(line), "{path}: lacks {line}");
        }
        assert_eq!(code.matches("--allow-downgrade").count(), 1, "{path}");
        let built = code.find("downgrade_args=()").expect("built");
        let ign = code.find("\"$IGN_BIN\" deploy projects").expect("ign");
        assert!(built < ign, "{path}: the flag is built before ign runs");
        assert!(
            code[ign..].contains("${downgrade_args[@]+\"${downgrade_args[@]}\"}"),
            "{path}"
        );
    }
    for table in [
        "Inputs of the `deploy-projects-check` action",
        "Inputs of the `deploy-projects-apply` action",
        "Inputs of the `deploy-projects-rehearse` action",
    ] {
        let at = readme
            .find(table)
            .unwrap_or_else(|| panic!("the README lacks {table}"));
        let rest = &readme[at..];
        let end = rest[1..]
            .find("\nInputs of the ")
            .map_or(rest.len(), |e| e + 1);
        assert!(
            rest[..end].contains("| `allow-downgrade` |"),
            "{table} lacks allow-downgrade"
        );
    }
}

/// `--rehearse <R> --check` runs only the rehearsal target's checks and both
/// gateways' identity reads, with GET requests alone, and stops: what the
/// rehearse action runs before it installs anything on the rehearsal
/// gateway. A target that is not a rehearsal target is refused before either
/// gateway is contacted; a gateway that reports another name or a redundancy
/// role other than Independent is refused after the reads, with nothing
/// written anywhere.
#[tokio::test]
async fn rehearse_check_runs_the_rehearsal_guards_only() {
    let env_server = MockServer::start().await;
    let rig_server = MockServer::start().await;
    let redundancy = |role: &str| {
        json!({"role": role, "activityLevel": "Active", "peerConnected": false,
               "hasConfigAccess": true, "syncPending": false, "failoverPending": false})
    };
    let run_with = |fx: &Fixture, env_uri: &str, rig_uri: &str| {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = dir.path().join("config.toml");
        std::fs::write(
            &config,
            format!(
                "active = \"dev\"\n\n[profiles.dev]\nurl = \"{env_uri}\"\nauth = {{ token_env = \"IGNITION_TOKEN\" }}\n\n[profiles.rig]\nurl = \"{rig_uri}\"\nauth = {{ token_env = \"IGNITION_TOKEN\" }}\n"
            ),
        )
        .expect("config");
        let mut args = check_args(fx, "dev");
        args.extend(["--rehearse".to_string(), "rig".to_string()]);
        let out = assert_cmd::Command::cargo_bin("ign")
            .expect("ign")
            .env("IGNITION_CLI_CONFIG", &config)
            .env("IGNITION_TOKEN", "mock:name-key")
            .env_remove("IGNITION_URL")
            .env_remove("IGNITION_PROFILE")
            .env_remove("IGNITION_JSON")
            .args(&args)
            .output()
            .expect("spawn ign");
        drop(dir);
        out
    };
    let put_rig = |fx: &Fixture, rehearsal: bool| {
        let rig_data = fx.data.parent().expect("scratch").join("rig-data");
        std::fs::create_dir_all(&rig_data).expect("rig data");
        put(
            &fx.targets,
            "targets/rig.yaml",
            format!(
                "schema_version: 1\ngateway: riggw\nmode: dev\n{}nodes:\n  master:\n    profile: rig\n    gateway_name: rig-gw\n    local:\n      data_dir: '{}'\n",
                if rehearsal { "rehearsal: true\n" } else { "" },
                rig_data.display()
            )
            .as_bytes(),
        );
    };

    // green: both gateways read, nothing else
    let fx = fixture();
    put_rig(&fx, true);
    mount_gateway_name(&env_server, "capgw", 1).await;
    mount_gateway_name(&rig_server, "rig-gw", 1).await;
    Mock::given(method("GET"))
        .and(path("/data/api/v1/redundancy"))
        .respond_with(ResponseTemplate::new(200).set_body_json(redundancy("Independent")))
        .with_priority(1)
        .mount(&rig_server)
        .await;
    let out = run_with(&fx, &env_server.uri(), &rig_server.uri());
    let data = data_of(&out);
    assert_eq!(data["rehearsal_env"], "rig", "{data}");
    assert_eq!(data["gateway_name"], "rig-gw", "{data}");
    assert_eq!(data["target_file"], "targets/rig.yaml", "{data}");
    for server in [&env_server, &rig_server] {
        let requests = methods(server).await;
        assert!(!requests.is_empty());
        assert_only_gets(&requests);
    }
    let rig_requests = methods(&rig_server).await;
    assert!(
        rig_requests
            .iter()
            .all(|(_, p)| p.contains("gateway-info") || p.contains("redundancy")),
        "only the identity reads: {rig_requests:?}"
    );

    // a target without `rehearsal: true` is refused before any request
    let env_server = MockServer::start().await;
    let rig_server = MockServer::start().await;
    let fx = fixture();
    put_rig(&fx, false);
    let out = run_with(&fx, &env_server.uri(), &rig_server.uri());
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(error_of(&out)["error"]["code"], "rehearsal_target_invalid");
    assert!(
        methods(&rig_server).await.is_empty(),
        "the rig was not contacted"
    );
    assert!(
        methods(&env_server).await.is_empty(),
        "env was not contacted"
    );

    // a node of a pair is refused after the reads
    let env_server = MockServer::start().await;
    let rig_server = MockServer::start().await;
    let fx = fixture();
    put_rig(&fx, true);
    mount_gateway_name(&env_server, "capgw", 1).await;
    mount_gateway_name(&rig_server, "rig-gw", 1).await;
    Mock::given(method("GET"))
        .and(path("/data/api/v1/redundancy"))
        .respond_with(ResponseTemplate::new(200).set_body_json(redundancy("Master")))
        .with_priority(1)
        .mount(&rig_server)
        .await;
    let out = run_with(&fx, &env_server.uri(), &rig_server.uri());
    assert_eq!(out.status.code(), Some(2));
    let err = error_of(&out);
    assert_eq!(err["error"]["code"], "rehearsal_target_invalid");
    assert!(
        err["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("Independent"),
        "{err}"
    );
    assert_only_gets(&methods(&rig_server).await);
    assert!(
        methods(&env_server)
            .await
            .iter()
            .all(|(verb, _)| verb == "GET"),
        "env is only read"
    );
}

/// I5: `--rehearse` accepts `--allow-downgrade`, so a downgrade can be
/// rehearsed; `--rollback-run` still refuses it as a usage error.
#[tokio::test]
async fn rehearse_accepts_allow_downgrade_and_rollback_run_refuses_it() {
    let fx = fixture();
    let server = MockServer::start().await;
    let mut rehearse = check_args(&fx, "dev");
    rehearse.retain(|a| a != "--check");
    rehearse.extend(
        ["--rehearse", "rig", "--allow-downgrade", "--yes"]
            .iter()
            .map(|s| (*s).to_string()),
    );
    let out = run(&server, &rehearse);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("cannot be used with"),
        "clap refused --rehearse with --allow-downgrade: {stderr}"
    );
    let out = run(
        &server,
        &rollback_args(&fx, "20261015T142233Z-a1b2c3", &["--allow-downgrade"]),
    );
    assert_eq!(out.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("cannot be used with"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// I3: the check and rehearse actions name the check key's variable in one
/// shared step, after the targets checkout and before ign runs: the target's
/// read login's `key_env` when it declares one, else `ssh-key-env`. The ign
/// step exports the key under that name with the IGN_* refusal rules; the
/// rehearse action also keeps it under `ssh-key-env`, which its rehearsal
/// target's ssh login names.
#[test]
fn check_and_rehearse_name_the_read_logins_key_variable() {
    let check = repo_file(CHECK_ACTION);
    let rehearse = repo_file(REHEARSE_ACTION);
    assert_eq!(
        shared_block(&check, "check-key-env"),
        shared_block(&rehearse, "check-key-env")
    );
    for (path, text, run_name) in [
        (CHECK_ACTION, &check, "Run ign deploy projects --check"),
        (
            REHEARSE_ACTION,
            &rehearse,
            "Run ign deploy projects --rehearse",
        ),
    ] {
        let steps = steps_of(text);
        let names: Vec<&str> = steps
            .iter()
            .map(|s| s.lines().next().unwrap_or_default())
            .collect();
        let at = |name: &str| {
            names
                .iter()
                .position(|l| l.contains(&format!("name: {name}")))
                .unwrap_or_else(|| panic!("{path}: no step {name}"))
        };
        let key = at("Name the check key's variable");
        assert!(at("Checkout targets") < key && key < at(run_name), "{path}");
        let step = step_named(&steps, "Name the check key's variable");
        assert!(step.contains("id: check_key"), "{path}: {step}");
        assert!(
            step.contains("IGN_SSH_KEY_ENV: ${{ inputs.ssh-key-env }}"),
            "{path}: {step}"
        );
        assert!(
            !step.contains("ssh-key }}"),
            "{path}: the key step sees no key"
        );
        let run = step_named(&steps, run_name);
        assert!(
            run.contains("IGN_SSH_KEY_ENV: ${{ steps.check_key.outputs.name }}"),
            "{path}: {run}"
        );
        let code = code_of(&run_block(run).expect("a script"));
        assert!(
            code.contains(
                "PATH|HOME|BASH_ENV|ENV|IFS|SHELLOPTS|PS4|CDPATH|GITHUB_*|RUNNER_*|ACTIONS_*|IGNITION_*|IGN_*|LD_*|DYLD_*)"
            ),
            "{path}: the refusal rules"
        );
    }
    let steps = steps_of(&rehearse);
    let run = step_named(&steps, "Run ign deploy projects --rehearse");
    assert!(run.contains("IGN_SSH_KEY_ENV_INPUT: ${{ inputs.ssh-key-env }}"));
    let code = code_of(&run_block(run).expect("a script"));
    assert!(
        code.contains("for key_var in \"${IGN_SSH_KEY_ENV:-}\" \"${IGN_SSH_KEY_ENV_INPUT:-}\"; do"),
        "{code}"
    );
    assert!(code.contains("export \"$key_var=$IGN_SSH_KEY\""), "{code}");
}

/// I3: what the shared key-name step answers, run with bash over a targets
/// file: the read login's `key_env` (block or flow style, quoted or not, the
/// same on both nodes), else `ssh-key-env`; two different read names, or one
/// that is not a variable name, stop the job.
#[cfg(unix)]
#[test]
fn check_key_env_step_resolves_the_name() {
    let check = repo_file(CHECK_ACTION);
    let steps = steps_of(&check);
    let run = run_block(step_named(&steps, "Name the check key's variable")).expect("a script");
    let script: String = run
        .lines()
        .map(|l| l.strip_prefix("        ").unwrap_or(l))
        .collect::<Vec<_>>()
        .join("\n");
    let read = |body: &str| format!("nodes:\n  master:\n    ssh:\n      key_env: MAIN\n{body}");
    let cases: Vec<(Option<String>, &str, Option<&str>)> = vec![
        (None, "IN", Some("IN")),
        (Some(read("      os: linux\n")), "IN", Some("IN")),
        (
            Some(read(
                "      read:\n        user: r\n        key_env: READ_K # why\n        home: /h\n      os: linux\n",
            )),
            "IN",
            Some("READ_K"),
        ),
        (
            Some(read("      read: {user: r, key_env: \"FLOW\", home: /h}\n")),
            "",
            Some("FLOW"),
        ),
        // a comment after `read:` still opens the block
        (
            Some(read(
                "      read: # read-only login\n        user: r\n        key_env: CMT\n        home: /h\n",
            )),
            "IN",
            Some("CMT"),
        ),
        (
            Some(format!(
                "{}  backup:\n    ssh:\n      read:\n        key_env: A\n",
                read("      read:\n        key_env: 'A'\n")
            )),
            "",
            Some("A"),
        ),
        (
            Some(format!(
                "{}  backup:\n    ssh:\n      read:\n        key_env: B\n",
                read("      read:\n        key_env: A\n")
            )),
            "",
            None,
        ),
        (
            Some(read("      read:\n        key_file: /k\n      os: linux\n")),
            "MAIN",
            Some("MAIN"),
        ),
        (
            Some(read("      read:\n        key_env: 'a b'\n")),
            "",
            None,
        ),
    ];
    for (yaml, input, want) in cases {
        let dir = tempfile::tempdir().expect("tempdir");
        let targets = dir.path().join("t");
        std::fs::create_dir_all(targets.join("targets")).expect("mkdir");
        if let Some(yaml) = &yaml {
            std::fs::write(targets.join("targets/prod.yaml"), yaml).expect("write");
        }
        let output = dir.path().join("out");
        std::fs::write(&output, "").expect("write");
        let out = std::process::Command::new("bash")
            .arg("-c")
            .arg(&script)
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("IGN_ENV", "prod")
            .env("IGN_SSH_KEY_ENV", input)
            .env("IGN_TARGETS_DIR", &targets)
            .env("GITHUB_OUTPUT", &output)
            .output()
            .expect("bash");
        let got = std::fs::read_to_string(&output).expect("read");
        match want {
            Some(name) => {
                assert!(
                    out.status.success(),
                    "{yaml:?}: {}",
                    String::from_utf8_lossy(&out.stdout)
                );
                assert_eq!(got, format!("name={name}\n"), "{yaml:?}");
            }
            None => {
                assert!(!out.status.success(), "{yaml:?} is refused");
                assert_eq!(got, "", "{yaml:?}: no output on a refusal");
            }
        }
    }
}

/// The first step refuses a bad environment name before any checkout or
/// download, and it sees no secret: the rehearsal environment must be named
/// like `env` and must be another one, since a rehearsal never runs on the
/// environment it rehearses.
#[test]
fn rehearse_action_refuses_bad_inputs_first() {
    let text = repo_file(REHEARSE_ACTION);
    let steps = steps_of(&text);
    let first = steps.first().expect("the action has steps");
    assert!(
        first.contains("name: Check the rehearsal inputs"),
        "the first step: {first}"
    );
    for line in [
        "IGN_ENV: ${{ inputs.env }}",
        "IGN_REHEARSAL_ENV: ${{ inputs.rehearsal-env }}",
    ] {
        assert!(first.contains(line), "the first step lacks {line}");
    }
    assert!(
        !first.to_ascii_lowercase().contains("token") && !first.contains("secrets."),
        "the first step sees no secret: {first}"
    );
    let run = run_block(first).expect("the first step runs a script");
    assert!(!run.contains("${{"), "an expression inside run:");
    for needle in [
        "[[ \"$IGN_ENV\" =~ ^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$ ]]",
        "[[ \"$IGN_REHEARSAL_ENV\" =~ ^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$ ]]",
        "[ \"$IGN_REHEARSAL_ENV\" != \"$IGN_ENV\" ]",
        "rehearsal-env must differ from env",
    ] {
        assert!(
            run.contains(needle),
            "the first step lacks {needle:?}: {run}"
        );
    }
}

/// Both profiles go into one generated `config.toml`, each with its own
/// `ssl_verify`; the file holds a url and the flag and no token; the token
/// steps never run here. The targets and install blocks are the check
/// action's, byte for byte.
#[test]
fn rehearse_action_writes_both_profiles_without_tokens() {
    let text = repo_file(REHEARSE_ACTION);
    let check = repo_file(CHECK_ACTION);
    for name in ["targets-args", "install-ign"] {
        assert_eq!(
            shared_block(&text, name),
            shared_block(&check, name),
            "{name} is the check action's block, verbatim"
        );
    }
    let steps = steps_of(&text);
    let targets = step_named(&steps, "Check targets inputs");
    assert!(
        targets.contains("IGN_TARGETS_REF: ${{ inputs.targets-ref }}")
            && targets.contains("IGN_TARGETS_TOKEN: ${{ inputs.targets-token }}"),
        "{targets}"
    );

    let step = step_named(&steps, "Write ign config");
    for line in [
        "IGN_MASTER_PROFILE: ${{ inputs.master-profile }}",
        "IGN_MASTER_URL: ${{ inputs.master-url }}",
        "IGN_MASTER_SSL_VERIFY: ${{ inputs.ssl-verify }}",
        "IGN_REHEARSAL_PROFILE: ${{ inputs.rehearsal-profile }}",
        "IGN_REHEARSAL_URL: ${{ inputs.rehearsal-url }}",
        "IGN_REHEARSAL_SSL_VERIFY: ${{ inputs.rehearsal-ssl-verify }}",
    ] {
        assert!(step.contains(line), "the config step lacks {line}");
    }
    assert!(
        !step.to_ascii_lowercase().contains("token"),
        "the config step must not see a token: {step}"
    );
    let run = run_block(step).expect("the config step runs a script");
    assert!(!run.contains("${{"), "an expression inside run:");
    assert!(run.contains("for pair in MASTER REHEARSAL; do"), "{run}");
    assert!(
        run.contains("printf '[profiles.\"%s\"]\\nurl = \"%s\"\\nssl_verify = %s\\n\\n'"),
        "the file holds a profile name, its url and the flag: {run}"
    );
    for refusal in [
        "ssl-verify must be exactly true or false",
        "rehearsal-ssl-verify must be exactly true or false",
        "rehearsal-profile must differ from master-profile",
    ] {
        assert!(run.contains(refusal), "the config step lacks {refusal:?}");
    }
    assert!(
        run.contains("echo \"IGNITION_CLI_CONFIG=$cfg_native\" >> \"$GITHUB_ENV\""),
        "{run}"
    );
}

/// What the rehearse artifact holds, nothing else: the record at
/// `deploy/<gateway>/rehearsals/<id>.json`, the rehearsal run's `run.json`,
/// `result.json` and `events.ndjson` under `rehearsal-run/`, and the two
/// envelopes at the root. The stage step copies those files by name, never a
/// tree, then refuses to upload when anything else is in the directory.
#[test]
fn rehearse_action_uploads_only_the_record_and_run_files() {
    let text = repo_file(REHEARSE_ACTION);
    let steps = steps_of(&text);

    let stage = step_named(&steps, "Stage rehearsal record");
    assert!(stage.contains("if: always()"), "{stage}");
    assert!(
        stage.contains("IGN_REPO_DIR: ${{ inputs.repo-dir }}"),
        "{stage}"
    );
    let run = run_block(stage).expect("the stage step runs a script");
    assert!(!run.contains("${{"), "an expression inside run:");
    let code = code_of(&run);
    // Files by name; no tree copy of `.ign/deploy`, which also holds the
    // run directory's pre-images.
    for tree_copy in ["cp -R", "cp -r", "cp -a", "rsync", "tar ", "zip "] {
        assert!(
            !code.contains(tree_copy),
            "the stage step uses {tree_copy:?}"
        );
    }
    assert!(
        code.contains("for f in run.json result.json events.ndjson; do"),
        "{code}"
    );
    assert!(
        code.contains("cp \"$run_dir/$f\" \"$art/rehearsal-run/$f\""),
        "{code}"
    );
    assert!(
        code.contains("cp \"$record\" \"$art/deploy/$gw/rehearsals/$id.json\""),
        "{code}"
    );
    assert!(
        code.contains("for f in rehearse.stdout.json rehearse.stderr.json; do")
            && code.contains("cp \"$out/$f\" \"$art/$f\""),
        "{code}"
    );
    // Nothing from the run directory goes below deploy/ (the apply action
    // copies deploy/ into .ign/deploy of its checkout).
    for line in code.lines().filter(|l| l.contains("$art/deploy")) {
        assert!(line.contains("$art/deploy/$gw/rehearsals"), "{line}");
    }
    // Only this run's files: newer than the marker, at most one of each.
    assert_eq!(
        code.matches("-newer \"$marker\"").count(),
        2,
        "both finds, the record's and the run directory's, take only what is newer: {code}"
    );
    for refusal in [
        "more than one record",
        "more than one run directory",
        "is not the record's id",
    ] {
        assert!(code.contains(refusal), "the stage step lacks {refusal:?}");
    }
    // The allowlist: five fixed names and the record's one pattern; anything
    // else, and every symlink or special file, fails the step.
    assert!(
        code.contains(
            "rehearse.stdout.json|rehearse.stderr.json|rehearsal-run/run.json|\
             rehearsal-run/result.json|rehearsal-run/events.ndjson) ;;"
        ),
        "{code}"
    );
    assert!(
        code.contains(
            "rec_re='^deploy/[^/[:cntrl:]]+/rehearsals/[0-9]{8}T[0-9]{6}Z-[0-9a-f]{6}\\.json$'"
        ),
        "{code}"
    );
    assert!(
        code.contains("! -type d ! -type f -print"),
        "a symlink or special file is found: {code}"
    );
    let refuse = code
        .find("refusing to upload: unexpected entries in the artifact staging directory")
        .expect("the refusal");
    assert!(
        code[refuse..].contains("exit 1"),
        "the refusal fails the step"
    );
    // The upload: always, from the staging directory, under the named artifact,
    // before the report step can fail the job.
    let upload = step_named(&steps, "Upload rehearsal record");
    for line in [
        "if: always()",
        "uses: actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9 # v7.0.2",
        "name: ${{ steps.artifact.outputs.name }}",
        "path: ${{ runner.temp }}/ign-artifacts",
    ] {
        assert!(upload.contains(line), "the upload lacks {line}: {upload}");
    }
    let position = |name: &str| {
        steps
            .iter()
            .position(|s| s.contains(&format!("name: {name}")))
            .unwrap_or_else(|| panic!("no step {name}"))
    };
    assert!(
        position("Run ign deploy projects --rehearse") < position("Stage rehearsal record")
            && position("Stage rehearsal record") < position("Upload rehearsal record")
            && position("Upload rehearsal record") < position("Report rehearsal"),
        "run, stage, upload, report: in that order"
    );

    // The name: ign-rehearsal-<env>[-<suffix>]-<run id>-<attempt>.
    let name = step_named(&steps, "Name the rehearsal artifact");
    assert!(name.contains("id: artifact"), "{name}");
    for line in [
        "IGN_ENV: ${{ inputs.env }}",
        "IGN_ARTIFACT_SUFFIX: ${{ inputs.artifact-suffix }}",
        "IGN_RUN_ID: ${{ github.run_id }}",
        "IGN_RUN_ATTEMPT: ${{ github.run_attempt }}",
    ] {
        assert!(name.contains(line), "the name step lacks {line}");
    }
    let run = code_of(&run_block(name).expect("the name step runs a script"));
    assert!(run.contains("name=\"ign-rehearsal-$IGN_ENV\""), "{run}");
    assert!(
        run.contains("name=\"$name-$IGN_ARTIFACT_SUFFIX\"")
            && run
                .contains("echo \"name=$name-$IGN_RUN_ID-$IGN_RUN_ATTEMPT\" >> \"$GITHUB_OUTPUT\""),
        "{run}"
    );
    assert!(
        run.contains("^([A-Za-z0-9][A-Za-z0-9._-]{0,39})?$"),
        "the suffix is bounded: {run}"
    );
}

/// A listing of the rehearsal's record or run directory (or the undo's or the
/// apply's run directory) that fails stops the stage step, so no artifact is staged from
/// an incomplete listing; the staging directory is removed. A stub find on PATH fails only the listings
/// that look for this run's entries (`-newer`).
#[cfg(unix)]
#[test]
fn stage_steps_fail_on_a_failed_listing() {
    use std::os::unix::fs::PermissionsExt;
    let id = "20261015T142233Z-a1b2c3";
    let real_find = ["/usr/bin/find", "/bin/find"]
        .into_iter()
        .find(|p| Path::new(p).exists())
        .expect("a find");
    let rows = [
        (
            REHEARSE_ACTION,
            "Stage rehearsal record",
            ".rehearse-start",
            true,
            format!("ign-artifacts/deploy/gw/rehearsals/{id}.json"),
        ),
        (
            ROLLBACK_ACTION,
            "Stage rollback records",
            ".rollback-start",
            false,
            "ign-artifacts/rollback-run/run.json".to_string(),
        ),
        (
            APPLY_ACTION,
            "Stage deploy records",
            ".apply-start",
            false,
            format!("ign-artifacts/gw/{id}/run.json"),
        ),
    ];
    for ((action, step, marker_name, rehearse, staged_rel), fail_listing) in
        rows.iter().flat_map(|row| [(row, false), (row, true)])
    {
        let text = repo_file(action);
        let script = run_block(step_named(&steps_of(&text), step)).expect("a script");
        let dir = tempfile::tempdir().expect("tempdir");
        let out_dir = dir.path().join("ign-out");
        std::fs::create_dir_all(&out_dir).expect("mkdir");
        let marker = out_dir.join(marker_name);
        std::fs::write(&marker, format!("{NONCE}\n")).expect("marker");
        let touched = std::process::Command::new("touch")
            .args(["-t", "202001010000"])
            .arg(&marker)
            .status()
            .expect("touch");
        assert!(touched.success());
        let gw = dir.path().join("project/sub/.ign/deploy/gw");
        if *rehearse {
            let rehearsals = gw.join("rehearsals");
            std::fs::create_dir_all(&rehearsals).expect("mkdir");
            std::fs::write(rehearsals.join(format!("{id}.json")), "{}").expect("record");
        } else {
            std::fs::create_dir_all(gw.join(id)).expect("mkdir");
            std::fs::write(gw.join(id).join("run.json"), "{}").expect("run.json");
        }
        let staged = dir.path().join(staged_rel);
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).expect("mkdir");
        let stub = bin.join("find");
        let body = if fail_listing {
            format!(
                "#!/bin/sh\ncase \" $* \" in *\" -newer \"*) echo 'find: stub failure' >&2; exit 1 ;; esac\nexec {real_find} \"$@\"\n"
            )
        } else {
            format!("#!/bin/sh\nexec {real_find} \"$@\"\n")
        };
        std::fs::write(&stub, body).expect("stub");
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let mut path = std::ffi::OsString::from(&bin);
        if let Some(rest) = std::env::var_os("PATH") {
            path.push(":");
            path.push(rest);
        }
        let output = dir.path().join("github_output");
        std::fs::write(&output, "").expect("output");
        let done = std::process::Command::new("bash")
            .arg("-c")
            .arg(&script)
            .current_dir(dir.path())
            .env("PATH", path)
            .env("RUNNER_TEMP", dir.path())
            .env("RUNNER_OS", "Linux")
            .env("GITHUB_OUTPUT", &output)
            .env("IGN_REPO_DIR", "sub")
            .env("IGN_STATE_NONCE", NONCE)
            .env("IGN_RUN_OUTCOME", "success")
            .output()
            .expect("bash");
        let log = format!(
            "{}{}",
            String::from_utf8_lossy(&done.stdout),
            String::from_utf8_lossy(&done.stderr)
        );
        if fail_listing {
            assert!(
                !done.status.success(),
                "{action}: a failed listing stops the stage: {log}"
            );
            assert!(log.contains("could not list"), "{action}: {log}");
            assert!(
                !dir.path().join("ign-artifacts").exists(),
                "the staging directory is removed"
            );
        } else {
            assert!(done.status.success(), "{action}: {log}");
            assert!(staged.exists(), "{action}: the record is staged: {log}");
        }
    }
}

/// A refused or failed stage never becomes an artifact. The stage step has an
/// id; the upload runs only when that step succeeded (and on every other
/// outcome of the ign step, a red rehearsal included); the stage step removes
/// its staging directory on every non-zero exit; and the report step sets
/// `verdict` green or a `rehearsal_id` only for a clean stage.
#[test]
fn rehearse_action_never_uploads_a_refused_staging_dir() {
    let text = repo_file(REHEARSE_ACTION);
    let steps = steps_of(&text);

    let stage = step_named(&steps, "Stage rehearsal record");
    assert!(stage.contains("id: stage"), "{stage}");
    let code = code_of(&run_block(stage).expect("the stage step runs a script"));
    // Whatever makes the step exit non-zero (a refusal, a failed copy, a
    // failed command under `set -e`) removes the staging directory first.
    let art_set = code
        .find("art=\"$root/ign-artifacts\"")
        .expect("the staging directory");
    let trap = code
        .find("trap 'rc=$?; rm -f \"$list\"; if [ \"$rc\" -ne 0 ]; then rm -rf \"$art\"; fi' EXIT")
        .expect("the stage step removes its staging directory when it fails");
    let first_use = code
        .find("mkdir -p \"$art\"")
        .expect("the staging directory is created");
    assert!(
        art_set < trap && trap < first_use,
        "the trap is set before the directory is created"
    );

    // The upload: only after a clean stage, and for nothing else.
    let upload = step_named(&steps, "Upload rehearsal record");
    assert!(
        upload.contains("\n      if: always() && steps.stage.outcome == 'success'\n"),
        "the upload runs only when the stage step succeeded: {upload}"
    );
    assert!(
        !upload.contains("steps.run.") && !upload.contains("exit_code"),
        "the upload does not look at the rehearsal's own verdict, so a red one still uploads: {upload}"
    );

    // The report: the stage outcome gates the green verdict and the id.
    let report = step_named(&steps, "Report rehearsal");
    assert!(
        report.contains("IGN_STAGE: ${{ steps.stage.outcome }}"),
        "{report}"
    );
    let script = report
        .split("script: |\n")
        .nth(1)
        .expect("the report holds a script");
    for needle in [
        "const staged = str(env.IGN_STAGE) === 'success';",
        "const ok = green && staged && recordStaged;",
        "const red = staged && redShape;",
        "core.setOutput('rehearsal_id', (ok || red) ? id : '');",
        "core.setOutput('verdict', (ok || red) ? verdict : '');",
        "staging the rehearsal record failed",
    ] {
        assert!(script.contains(needle), "the report lacks {needle:?}");
    }
    // Nothing else sets those two outputs.
    for name in ["rehearsal_id", "verdict"] {
        assert_eq!(
            script.matches(&format!("core.setOutput('{name}'")).count(),
            1,
            "{name} is set in one place"
        );
    }
}

/// A red rehearsal (`data.ok: false`, `deploy_rehearsal_red`, exit 6) fails
/// the job with `rehearsal red at <failed_at>`, after the artifact is
/// uploaded; a green one needs exit 0, `data.ok` true and the verdict `green`.
/// The id is checked against the shape ign mints before it is an output, and
/// a green verdict without the record in the artifact is a failure.
#[test]
fn rehearse_action_fails_red_with_the_step() {
    let text = repo_file(REHEARSE_ACTION);
    let steps = steps_of(&text);
    let report = step_named(&steps, "Report rehearsal");
    assert!(report.contains("id: report"), "{report}");
    assert!(report.contains("if: always()"), "{report}");
    assert!(
        report.contains(
            "uses: actions/github-script@3a2844b7e9c422d3c10d287c895573f7108da1b3 # v9.0.0"
        ),
        "{report}"
    );
    for line in [
        "IGN_ENV: ${{ inputs.env }}",
        "IGN_REHEARSAL_ENV: ${{ inputs.rehearsal-env }}",
        "IGN_RELEASE: ${{ inputs.release }}",
        "IGN_EXIT: ${{ steps.run.outputs.exit_code }}",
    ] {
        assert!(report.contains(line), "the report lacks {line}");
    }
    // The last step: nothing runs after the one that fails the job.
    assert!(
        steps
            .last()
            .is_some_and(|s| s.contains("name: Report rehearsal")),
        "the report is the last step"
    );

    let script = report
        .split("script: |\n")
        .nth(1)
        .expect("the report holds a script");
    assert!(!script.contains("${{"), "an expression inside the script");

    // The headline, as the brief words it, and the failure.
    assert!(
        script.contains("'rehearsal red at ' + (failedAt !== '' ? failedAt : 'an unknown step')"),
        "the red headline: {script}"
    );
    assert!(script.contains("core.setFailed(headline)"), "{script}");
    // Red: the success envelope's data says so, and the exit is 6.
    for needle in [
        "exitRaw === '6'",
        "d.ok === false",
        "d.slug === 'deploy_rehearsal_red'",
        "verdict === 'red'",
    ] {
        assert!(script.contains(needle), "red is not decided by {needle}");
    }
    // Green: exit 0, data.ok true, verdict green, and a record to apply.
    for needle in [
        "exitRaw === '0'",
        "d.ok === true",
        "verdict === 'green'",
        "recordStaged",
    ] {
        assert!(script.contains(needle), "green is not decided by {needle}");
    }
    // The id: the generator's shape (six lowercase hex), checked before it
    // is set as an output, and the same shape the apply action takes.
    let re = "^[0-9]{8}T[0-9]{6}Z-[0-9a-f]{6}$";
    assert!(script.contains(&format!("/{re}/")), "{script}");
    assert!(
        script.contains("RunId::generate_at")
            && script.contains("crates/ignition-core/src/deploy/apply/run_store.rs"),
        "the id shape cites the generator"
    );
    let checked = script.find("idRe.test(").expect("the id is tested");
    let output = script
        .find("core.setOutput('rehearsal_id'")
        .expect("the id is an output");
    assert!(checked < output, "the id is tested before it is an output");
    for name in ["rehearsal_id", "verdict", "failed_at", "tags_sha256"] {
        assert!(
            script.contains(&format!("core.setOutput('{name}'")),
            "{name} is not set"
        );
    }
    // The red verdict still sets its outputs: a later job reads them.
    assert!(
        script.contains("(ok || red) ? id : ''"),
        "red keeps its id: {script}"
    );
    // The record is where the apply action looks for it.
    assert!(
        script.contains("path.join(artDir, 'deploy')")
            && script.contains("'rehearsals'")
            && script.contains("id + '.json'"),
        "{script}"
    );
    // ign's own words reach the summary as text, never a shell.
    assert!(script.contains("fence("), "{script}");
}

/// The hand-over to the apply action: the record's path in the rehearse
/// artifact is `deploy/<gateway>/rehearsals/<id>.json`, which is ign's
/// `.ign/deploy/<gateway>/rehearsals/<id>.json` without the `.ign/`, and is
/// the path the apply action looks up and copies; the run directory goes
/// elsewhere, so the apply copy never brings it into `.ign/deploy`; and both
/// actions take the id in the shape ign mints.
#[test]
fn rehearse_artifact_is_what_the_apply_action_reads() {
    let rehearse = repo_file(REHEARSE_ACTION);
    let apply = repo_file(APPLY_ACTION);

    // ign's layout, from ign.
    let record_rel = ignition_core::actions::deploy_projects::rehearsal_record_rel("<gw>", "<id>");
    assert_eq!(
        record_rel,
        format!(
            ".ign/deploy/<gw>/{}/<id>.json",
            ignition_core::actions::deploy_projects::REHEARSALS_DIR
        )
    );
    let in_artifact = record_rel
        .strip_prefix(".ign/")
        .expect("the record lives below .ign/");
    let top = in_artifact.split('/').next().expect("a first segment");
    assert_eq!(top, "deploy");

    // The rehearse side writes it there, and writes nothing else below it.
    let steps = steps_of(&rehearse);
    let stage = code_of(&run_block(step_named(&steps, "Stage rehearsal record")).expect("stage"));
    let written = stage
        .replace("$gw", "<gw>")
        .replace("$id.json", "<id>.json");
    assert!(
        written.contains(&format!("cp \"$record\" \"$art/{in_artifact}\"")),
        "the rehearse artifact does not hold {in_artifact}: {written}"
    );
    assert!(
        stage.contains("\"$art/rehearsal-run/$f\""),
        "the run directory's files go to rehearsal-run/"
    );

    // The apply side looks it up there and copies deploy/ only.
    let apply_steps = steps_of(&apply);
    let apply_run = code_of(
        &run_block(step_named(&apply_steps, "Run ign deploy projects")).expect("the apply script"),
    );
    let looked_up = apply_run
        .replace("deploy/*/", "deploy/<gw>/")
        .replace("\"$IGN_REHEARSAL_ID\".json", "<id>.json");
    assert!(
        looked_up.contains(&format!("\"$art_src\"/{in_artifact}")),
        "the apply action does not look for {in_artifact}: {looked_up}"
    );
    assert!(
        apply_run.contains(&format!(
            "cp -R -- \"$art_src/{top}/.\" \"$ign_dir/{top}/\""
        )),
        "the apply action copies {top}/ and nothing above it: {apply_run}"
    );

    // One id shape in both, the generator's.
    let re = "^[0-9]{8}T[0-9]{6}Z-[0-9a-f]{6}$";
    assert!(apply.contains(re), "the apply action lacks {re}");
    assert!(rehearse.contains(re), "the rehearse action lacks {re}");
    for _ in 0..50 {
        let id = ignition_core::deploy::apply::run_store::RunId::generate();
        assert!(
            is_generated_run_id_shape(id.as_str()),
            "the generator minted {id:?}, which does not have the shape {re}"
        );
    }
}

/// The README documents the rehearse action: every input it declares, its
/// outputs, the artifact's layout and the hand-over to the apply action.
#[test]
fn readme_documents_the_rehearse_action() {
    let readme = repo_file("README.md");
    let section = readme
        .split("Inputs of the `deploy-projects-rehearse` action:")
        .nth(1)
        .and_then(|t| t.split("**Undoing an apply.**").next())
        .expect("the README's rehearse action section");
    for name in action_input_names(&repo_file(REHEARSE_ACTION)) {
        assert!(
            section.contains(&format!("`{name}`")),
            "the README's rehearse section lacks the input {name}"
        );
    }
    for name in action_output_names(&repo_file(REHEARSE_ACTION)) {
        assert!(
            section.contains(&format!("`{name}`")),
            "the README's rehearse section lacks the output {name}"
        );
    }
    let flat = section.split_whitespace().collect::<Vec<_>>().join(" ");
    for needle in [
        "ign-rehearsal-<env>[-<suffix>]-<run id>-<attempt>",
        "deploy/<gateway>/rehearsals/<rehearsal id>.json",
        "rehearsal-run/",
        "rehearse.stdout.json",
        "rehearse.stderr.json",
        "rehearsal red at <failed_at>",
        "steps.stage.outcome == 'success'",
        "removes its staging directory",
        "rehearsal-id",
        "rehearsal-artifact",
    ] {
        assert!(
            flat.contains(needle),
            "the README's rehearse section lacks {needle:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// The rollback action: `deploy-projects-rollback`.
// ---------------------------------------------------------------------------

const ROLLBACK_ACTION: &str = ".github/actions/deploy-projects-rollback/action.yml";

/// The rollback action takes the apply action's inputs with the same names,
/// requirements and defaults, plus `run-id` and `release`; it outputs the
/// classified outcome and the recovery text. Nothing else is declared. It has
/// no `git-token`: `--rollback-run` reads the gateway host's copy of the run
/// and the gateway's own `.git`, never the project's remote.
#[test]
fn rollback_action_declares_its_inputs_and_outputs() {
    let text = repo_file(ROLLBACK_ACTION);
    let apply = repo_file(APPLY_ACTION);

    let copied = [
        "env",
        "ign-version",
        "master-profile",
        "master-url",
        "master-token",
        "backup-profile",
        "backup-url",
        "backup-token",
        "ssh-key-env",
        "ssh-key",
        "targets-token",
        "targets-repository",
        "targets-sha",
        "targets-dir",
        "repo-dir",
        "ssl-verify",
        "verify-attestation",
        "artifact-suffix",
        "project-ref",
    ];
    for name in copied {
        let want = input_contract(&apply, name);
        assert!(!want.is_empty(), "the apply action's {name} has a contract");
        assert_eq!(input_contract(&text, name), want, "{name}");
    }
    for name in ["run-id", "release"] {
        assert_eq!(input_contract(&text, name), ["required: true"], "{name}");
    }
    let mut want: Vec<String> = copied.iter().map(|s| s.to_string()).collect();
    want.extend(["run-id", "release"].map(String::from));
    let mut got = action_input_names(&text);
    got.sort();
    want.sort();
    assert_eq!(got, want, "the declared inputs");

    assert_eq!(action_output_names(&text), ["outcome", "recovery"]);
    for name in ["outcome", "recovery"] {
        assert_eq!(
            action_output_value(&text, name),
            format!("${{{{ steps.report.outputs.{name} }}}}"),
            "{name}"
        );
    }
}

/// The ign step undoes one run and nothing else: the command line is exactly
/// `--rollback-run <run id> --repo <project> --targets <targets> --yes --json`
/// after `--env`. `release` selects the checkout and never reaches ign (the
/// flag refuses `--release`), the run id is checked against the shape ign
/// mints before it is an argument, and the step ends in an output, not a
/// failure, so the stage, upload and report steps run on every exit.
#[test]
fn rollback_action_runs_rollback_run() {
    let text = repo_file(ROLLBACK_ACTION);
    let apply = repo_file(APPLY_ACTION);
    let steps = steps_of(&text);
    let step = step_named(&steps, "Run ign deploy projects --rollback-run");
    assert!(step.contains("id: run"), "{step}");
    // The inputs reach the shell as step environment, never inside run:.
    for line in [
        "IGN_ENV: ${{ inputs.env }}",
        "IGN_RUN_ID: ${{ inputs.run-id }}",
        "IGN_REPO_DIR: ${{ inputs.repo-dir }}",
        "IGN_SSH_KEY_ENV: ${{ inputs.ssh-key-env }}",
        "IGN_MASTER_PROFILE: ${{ inputs.master-profile }}",
        "IGN_BACKUP_PROFILE: ${{ inputs.backup-profile }}",
    ] {
        assert!(step.contains(line), "the ign step lacks {line}");
    }
    // The release only selects the checkout: this step never sees it.
    assert!(
        !step.contains("inputs.release") && !step.contains("IGN_RELEASE"),
        "the ign step names the release: {step}"
    );
    let run = run_block(step).expect("the ign step runs a script");
    assert!(!run.contains("${{"), "an expression inside run:");
    let code = code_of(&run);

    // The one command line, flattened.
    assert_eq!(code.matches("\"$IGN_BIN\" deploy projects").count(), 1);
    let ign_at = code
        .find("\"$IGN_BIN\" deploy projects")
        .expect("the ign command line");
    let redirect = "> \"$out/rollback.stdout.json\" 2> \"$out/rollback.stderr.json\"";
    let command_len = code[ign_at..]
        .find(redirect)
        .expect("the envelopes are written to the artifact's two root files");
    let flat = code[ign_at..ign_at + command_len]
        .replace("\\\n", " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert_eq!(
        flat,
        "\"$IGN_BIN\" deploy projects --env \"$IGN_ENV\" --rollback-run \"$IGN_RUN_ID\" \
         --repo \"$repo\" --targets \"$IGN_TARGETS_DIR\" --yes --json"
    );
    for never in [
        "--release",
        "--check",
        "--artifact-sha256",
        "--tags-sha256",
        "--rehearse",
        "--rehearsal",
        "--allow-",
        "--discard-",
        "--designers",
    ] {
        assert!(!code.contains(never), "the ign step passes {never}");
    }
    assert!(
        code.contains("repo=\"project/$IGN_REPO_DIR\""),
        "--repo is the project checkout: {code}"
    );

    // The run id: the generator's shape, cited, checked before the command.
    assert!(
        run.contains("RunId::generate_at")
            && run.contains("crates/ignition-core/src/deploy/apply/run_store.rs"),
        "the run id shape cites the generator"
    );
    let checked = code
        .find("[[ \"$IGN_RUN_ID\" =~ ^[0-9]{8}T[0-9]{6}Z-[0-9a-f]{6}$ ]]")
        .expect("the run id is checked in the ign step");
    assert!(checked < ign_at, "the run id is checked before ign runs");

    // The marker the stage step reads is touched right before ign runs, and
    // the step ends in its exit code as an output.
    let marker = code
        .find("printf '%s\\n' \"$IGN_STATE_NONCE\" > \"$out/.rollback-start\"")
        .expect("the start marker");
    assert!(marker < ign_at, "the marker comes before ign");
    assert!(
        code.contains("echo \"exit_code=$rc\" >> \"$GITHUB_OUTPUT\"")
            && code.trim_end().ends_with("exit 0"),
        "{code}"
    );

    // A pair target whose tag-owning undo reads the backup: the apply's
    // detection of `nodes.backup`, verbatim, and the refusal that follows it,
    // before ign runs. `--rollback-run` always owns tags, so it is not gated
    // on a tag hash as the apply's is.
    let awk = |t: &str| {
        let from = t
            .find("declared=\"$(awk '")
            .expect("the nodes.backup detection");
        let tail = "' \"$target_file\")\"";
        let len = t[from..].find(tail).expect("its end") + tail.len();
        t[from..from + len].to_string()
    };
    assert_eq!(awk(&text), awk(&apply), "the nodes.backup detection");
    assert!(
        code.contains("if [ -z \"${IGN_BACKUP_PROFILE:-}\" ] && [ -f \"$target_file\" ]; then")
            && code.contains("declares nodes.backup")
            && code.contains("pass backup-profile"),
        "{code}"
    );
}

/// The ign environment, the install, the config and the targets are the
/// apply action's blocks byte for byte, the checkouts read the release and
/// the commit the apply read, and every input is validated before anything is
/// checked out or downloaded.
#[test]
fn rollback_action_copies_the_apply_actions_blocks_and_checks_inputs_first() {
    let text = repo_file(ROLLBACK_ACTION);
    let apply = repo_file(APPLY_ACTION);
    for name in ["targets-args", "install-ign", "write-config", "ign-env"] {
        assert_eq!(
            shared_block(&text, name),
            shared_block(&apply, name),
            "{name} is the apply action's block, verbatim"
        );
    }
    // The apply action's verification of the targets commit, too.
    let steps = steps_of(&text);
    let apply_steps = steps_of(&apply);
    assert_eq!(
        step_named(&steps, "Verify targets commit").trim_end(),
        step_named(&apply_steps, "Verify targets commit").trim_end(),
        "the targets commit is verified as the apply does"
    );

    let first = steps.first().expect("the action has steps");
    assert!(
        first.contains("name: Check the rollback inputs"),
        "the first step: {first}"
    );
    for line in [
        "IGN_ENV: ${{ inputs.env }}",
        "IGN_RUN_ID: ${{ inputs.run-id }}",
        "IGN_RELEASE: ${{ inputs.release }}",
        "IGN_CHECKED_TARGETS_SHA: ${{ inputs.targets-sha }}",
    ] {
        assert!(first.contains(line), "the first step lacks {line}");
    }
    let run = run_block(first).expect("the first step runs a script");
    assert!(!run.contains("${{"), "an expression inside run:");
    for needle in [
        "[[ \"$IGN_ENV\" =~ ^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$ ]]",
        "[[ \"$IGN_RUN_ID\" =~ ^[0-9]{8}T[0-9]{6}Z-[0-9a-f]{6}$ ]]",
        "[[ \"$IGN_RELEASE\" =~ ^[A-Za-z0-9][A-Za-z0-9._+-]{0,63}$ ]]",
        "[[ \"$IGN_CHECKED_TARGETS_SHA\" =~ ^[0-9a-f]{40}$ ]]",
        "the run-id input is not an ign run id",
        "release must be a tag",
    ] {
        assert!(
            run.contains(needle),
            "the first step lacks {needle:?}: {run}"
        );
    }
    let position = |name: &str| {
        steps
            .iter()
            .position(|s| s.contains(&format!("name: {name}")))
            .unwrap_or_else(|| panic!("no step {name}"))
    };
    assert_eq!(position("Check the rollback inputs"), 0);
    for later in [
        "Checkout project",
        "Checkout targets",
        "Install ign",
        "Write ign config",
    ] {
        assert!(position(later) > 0, "{later} comes after the input check");
    }

    // The project checkout is the release's tree, with its history, and
    // keeps no credential; the targets are read at the commit the apply read.
    let project = step_named(&steps, "Checkout project");
    for line in [
        "uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1",
        "ref: ${{ inputs.project-ref || format('refs/tags/{0}', inputs.release) }}",
        "path: project",
        "fetch-depth: 0",
        "persist-credentials: false",
        "GIT_CONFIG_VALUE_0: 'false'",
    ] {
        assert!(project.contains(line), "the project checkout lacks {line}");
    }
    let targets = step_named(&steps, "Checkout targets");
    for line in [
        "uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1",
        "repository: ${{ inputs.targets-repository }}",
        "ref: ${{ inputs.targets-sha }}",
        "token: ${{ inputs.targets-token }}",
        "path: targets",
        "sparse-checkout: ${{ inputs.targets-dir }}",
        "persist-credentials: false",
    ] {
        assert!(targets.contains(line), "the targets checkout lacks {line}");
    }
    assert!(!targets.contains("fetch-depth"), "{targets}");
    let check = step_named(&steps, "Check targets inputs");
    assert!(
        check.contains("IGN_TARGETS_REF: ${{ inputs.targets-sha }}")
            && check.contains("IGN_TARGETS_TOKEN: ${{ inputs.targets-token }}"),
        "{check}"
    );
    // The two git steps of the family keep line endings as they are.
    assert!(
        step_named(&steps, "Run ign deploy projects --rollback-run")
            .contains("GIT_CONFIG_VALUE_0: 'false'"),
        "the ign step sets core.autocrlf=false"
    );
}

/// The three secrets reach ign only as step environment of the two steps that
/// need them (the input check, which tests them for emptiness, and the ign
/// step, which hands them over under the names ign reads), never inside a
/// `run:` block, never to the config step, never to the report step. No shell
/// step sets the outputs: the report step does, from the envelopes.
#[test]
fn rollback_action_hands_secrets_to_ign_only() {
    let text = repo_file(ROLLBACK_ACTION);
    let steps = steps_of(&text);
    for (input, line) in [
        (
            "master-token",
            "IGN_MASTER_TOKEN: ${{ inputs.master-token }}",
        ),
        (
            "backup-token",
            "IGN_BACKUP_TOKEN: ${{ inputs.backup-token }}",
        ),
        ("ssh-key", "IGN_SSH_KEY: ${{ inputs.ssh-key }}"),
    ] {
        let uses: Vec<&str> = text
            .lines()
            .filter(|l| l.contains(&format!("inputs.{input} ")))
            .collect();
        assert_eq!(uses.len(), 2, "{input}: {uses:?}");
        for use_ in &uses {
            assert_eq!(use_.trim(), line, "{input}");
        }
        let carriers: Vec<&String> = steps.iter().filter(|s| s.contains(line)).collect();
        assert_eq!(carriers.len(), 2, "{input}");
        assert!(
            carriers[0].contains("name: Check the rollback inputs")
                && carriers[1].contains("name: Run ign deploy projects --rollback-run"),
            "{input}: {carriers:?}"
        );
    }
    for step in &steps {
        if let Some(run) = run_block(step) {
            assert!(!run.contains("${{"), "an expression inside run:");
            let code = code_of(&run);
            for needle in ["inputs.", "recovery", "outcome="] {
                assert!(
                    !code.contains(needle),
                    "a run: block names {needle}:\n{run}"
                );
            }
        }
    }
    let config = step_named(&steps, "Write ign config");
    assert!(
        !config.to_ascii_lowercase().contains("token"),
        "the config step must not see a token: {config}"
    );
    let report = step_named(&steps, "Report rollback");
    assert!(
        !report.to_ascii_lowercase().contains("token")
            && !report.contains("secrets.")
            && !report.contains("IGN_SSH_KEY"),
        "the report step must not see a secret: {report}"
    );
    // The apply action's git token has no counterpart here.
    assert!(
        !text.contains("git-token") && !text.contains("IGNITION_GIT_TOKEN"),
        "--rollback-run reads no project remote"
    );
}

/// What the rollback artifact holds, nothing else: the undo's own
/// `run.json`, `result.json` and `events.ndjson` under `rollback-run/`, and
/// the two envelopes at the root. The stage step copies those files by name,
/// never a tree (the run directory also holds tag pre-images), takes only
/// what is newer than the start marker, at most one run directory, then
/// refuses when anything else is in the directory.
#[test]
fn rollback_action_uploads_only_the_run_files_and_envelopes() {
    let text = repo_file(ROLLBACK_ACTION);
    let steps = steps_of(&text);

    let stage = step_named(&steps, "Stage rollback records");
    assert!(stage.contains("if: always()"), "{stage}");
    assert!(
        stage.contains("IGN_REPO_DIR: ${{ inputs.repo-dir }}"),
        "{stage}"
    );
    let run = run_block(stage).expect("the stage step runs a script");
    assert!(!run.contains("${{"), "an expression inside run:");
    let code = code_of(&run);
    for tree_copy in ["cp -R", "cp -r", "cp -a", "rsync", "tar ", "zip "] {
        assert!(
            !code.contains(tree_copy),
            "the stage step uses {tree_copy:?}"
        );
    }
    assert!(
        code.contains("for f in run.json result.json events.ndjson; do"),
        "{code}"
    );
    assert!(
        code.contains("cp \"$run_dir/$f\" \"$art/rollback-run/$f\""),
        "{code}"
    );
    assert!(
        code.contains("for f in rollback.stdout.json rollback.stderr.json; do")
            && code.contains("cp \"$out/$f\" \"$art/$f\""),
        "{code}"
    );
    assert_eq!(
        code.matches("-newer \"$marker\"").count(),
        1,
        "the run directory find takes only what is newer than the marker: {code}"
    );
    assert!(code.contains("marker=\"$out/.rollback-start\""), "{code}");
    assert!(
        code.contains("more than one run directory"),
        "the stage step refuses a second run directory"
    );
    assert!(
        code.contains(
            "rollback.stdout.json|rollback.stderr.json|rollback-run/run.json|\
             rollback-run/result.json|rollback-run/events.ndjson) ;;"
        ),
        "{code}"
    );
    assert!(
        code.contains("! -type d ! -type f -print"),
        "a symlink or special file is found: {code}"
    );
    let refuse = code
        .find("refusing to upload: unexpected entries in the artifact staging directory")
        .expect("the refusal");
    assert!(
        code[refuse..].contains("exit 1"),
        "the refusal fails the step"
    );

    // The upload: from the staging directory, under the named artifact, before
    // the report step can fail the job.
    let upload = step_named(&steps, "Upload rollback records");
    for line in [
        "uses: actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9 # v7.0.2",
        "name: ${{ steps.artifact.outputs.name }}",
        "path: ${{ runner.temp }}/ign-artifacts",
    ] {
        assert!(upload.contains(line), "the upload lacks {line}: {upload}");
    }
    let position = |name: &str| {
        steps
            .iter()
            .position(|s| s.contains(&format!("name: {name}")))
            .unwrap_or_else(|| panic!("no step {name}"))
    };
    assert!(
        position("Run ign deploy projects --rollback-run") < position("Stage rollback records")
            && position("Stage rollback records") < position("Upload rollback records")
            && position("Upload rollback records") < position("Report rollback"),
        "run, stage, upload, report: in that order"
    );

    // The name: ign-rollback-<env>[-<suffix>]-<run id>-<attempt>, where the
    // run id is the workflow run's.
    let name = step_named(&steps, "Name the rollback artifact");
    assert!(name.contains("id: artifact"), "{name}");
    for line in [
        "IGN_ENV: ${{ inputs.env }}",
        "IGN_ARTIFACT_SUFFIX: ${{ inputs.artifact-suffix }}",
        "IGN_WORKFLOW_RUN_ID: ${{ github.run_id }}",
        "IGN_RUN_ATTEMPT: ${{ github.run_attempt }}",
    ] {
        assert!(name.contains(line), "the name step lacks {line}");
    }
    let run = code_of(&run_block(name).expect("the name step runs a script"));
    assert!(run.contains("name=\"ign-rollback-$IGN_ENV\""), "{run}");
    assert!(
        run.contains("name=\"$name-$IGN_ARTIFACT_SUFFIX\"")
            && run.contains(
                "echo \"name=$name-$IGN_WORKFLOW_RUN_ID-$IGN_RUN_ATTEMPT\" >> \"$GITHUB_OUTPUT\""
            ),
        "{run}"
    );
    assert!(
        run.contains("^([A-Za-z0-9][A-Za-z0-9._-]{0,39})?$"),
        "the suffix is bounded: {run}"
    );
}

/// A refused or failed stage never becomes an artifact. The stage step has an
/// id, removes its staging directory on every non-zero exit, and the upload
/// runs only when that step succeeded, whatever ign returned.
#[test]
fn rollback_action_never_uploads_a_refused_staging_dir() {
    let text = repo_file(ROLLBACK_ACTION);
    let steps = steps_of(&text);

    let stage = step_named(&steps, "Stage rollback records");
    assert!(stage.contains("id: stage"), "{stage}");
    let code = code_of(&run_block(stage).expect("the stage step runs a script"));
    let art_set = code
        .find("art=\"$root/ign-artifacts\"")
        .expect("the staging directory");
    let trap = code
        .find("trap 'rc=$?; rm -f \"$list\"; if [ \"$rc\" -ne 0 ]; then rm -rf \"$art\"; fi' EXIT")
        .expect("the stage step removes its staging directory when it fails");
    let first_use = code
        .find("mkdir -p \"$art\"")
        .expect("the staging directory is created");
    assert!(
        art_set < trap && trap < first_use,
        "the trap is set before the directory is created"
    );

    // A failed stage is a warning after a verified undo: without
    // continue-on-error the failed step fails the composite action whatever
    // the report returns. The step's outcome stays `failure`, so the upload
    // guard and the report's warning still see it.
    assert!(
        stage.contains("\n      continue-on-error: true\n"),
        "the stage step does not fail the action: {stage}"
    );

    let upload = step_named(&steps, "Upload rollback records");
    assert!(
        upload.contains("\n      if: always() && steps.stage.outcome == 'success'\n"),
        "the upload runs only when the stage step succeeded: {upload}"
    );
    assert!(
        !upload.contains("steps.run.") && !upload.contains("exit_code"),
        "the upload does not look at ign's verdict: {upload}"
    );
}

/// A verified undo is the one green result, and ign reports it as exit 6 with
/// `data.ok` false, the slug `deploy_rolled_back` and the outcome
/// `rolled_back` or `tags_rolled_back` (the verdict an automatic rollback
/// ends with too), so that is what the report step accepts. Every other
/// result fails the job with a headline that says a person must recover, and
/// for `rollback_failed`, `deploy_run_invalid` and `deploy_journal_present`
/// the stderr message is the `recovery` output.
#[test]
fn rollback_action_names_a_person_on_failure() {
    use ignition_core::actions::deploy_projects::ProjectOutcome;
    use ignition_core::error::{CoreError, RollbackFailure, RollbackScope};

    let text = repo_file(ROLLBACK_ACTION);
    let steps = steps_of(&text);
    let report = step_named(&steps, "Report rollback");
    assert!(report.contains("id: report"), "{report}");
    assert!(report.contains("if: always()"), "{report}");
    assert!(
        report.contains(
            "uses: actions/github-script@3a2844b7e9c422d3c10d287c895573f7108da1b3 # v9.0.0"
        ),
        "{report}"
    );
    for line in [
        "IGN_ENV: ${{ inputs.env }}",
        "IGN_RUN_ID: ${{ inputs.run-id }}",
        "IGN_RELEASE: ${{ inputs.release }}",
        "IGN_EXIT: ${{ steps.run.outputs.exit_code }}",
        "IGN_STAGE: ${{ steps.stage.outcome }}",
    ] {
        assert!(report.contains(line), "the report lacks {line}");
    }
    // The last step: nothing runs after the one that fails the job.
    assert!(
        steps
            .last()
            .is_some_and(|s| s.contains("name: Report rollback")),
        "the report is the last step"
    );
    let script = report
        .split("script: |\n")
        .nth(1)
        .expect("the report holds a script");
    assert!(!script.contains("${{"), "an expression inside the script");

    // ign's own words, from ign: the verdict, its outcomes and the codes.
    let verdict_slug = ignition_core::deploy::apply::ROLLED_BACK_SLUG;
    let outcomes = [
        ProjectOutcome::RolledBack.as_str(),
        ProjectOutcome::TagsRolledBack.as_str(),
    ];
    let failure = RollbackFailure {
        run_id: "20261015T142233Z-a1b2c3".into(),
        env: "prod".into(),
        run_dir: None,
        journal: "j".into(),
        cause: "rollback_run: x".into(),
        scope: RollbackScope::Projects,
    };
    let errors = [
        CoreError::RollbackFailed(Box::new(failure)),
        CoreError::DeployRunInvalid {
            run_id: "20261015T142233Z-a1b2c3".into(),
            problem: "p".into(),
        },
        CoreError::DeployJournalPresent {
            run_id: "20261015T142233Z-a1b2c3".into(),
            env: "prod".into(),
            location: "l".into(),
            recover_with: None,
        },
    ];
    let codes: Vec<&str> = errors.iter().map(CoreError::code).collect();
    assert_eq!(
        codes,
        [
            "rollback_failed",
            "deploy_run_invalid",
            "deploy_journal_present"
        ]
    );
    for err in &errors {
        assert_eq!(err.exit_code(), 6, "{}", err.code());
    }

    // Green: a verified undo and nothing else.
    assert!(
        script.contains(
            "const data = so && so.ok === true && so.data && typeof so.data === 'object' ? so.data : null;"
        ),
        "the verdict is read from a success envelope: {script}"
    );
    let green = format!(
        "if (exitRaw === '6' && data && data.ok === false && data.slug === '{verdict_slug}' \
         && ['{}', '{}'].includes(data.outcome)) {{",
        outcomes[0], outcomes[1]
    );
    assert!(
        script.contains(&green),
        "green is exactly a verified undo ({green}): {script}"
    );
    // That is the only branch that returns ok.
    assert_eq!(
        script.matches("result(true,").count(),
        1,
        "one green result: {script}"
    );
    // Red: the three codes name the recovery, and every failure says who.
    let list = codes
        .iter()
        .map(|c| format!("'{c}'"))
        .collect::<Vec<_>>()
        .join(", ");
    assert!(
        script.contains(&format!("const recoveryCodes = [{list}];")),
        "{script}"
    );
    assert!(
        script.contains("const person = 'a person must recover';"),
        "{script}"
    );
    assert!(
        script.contains("if (!r.ok) core.setFailed(r.headline);"),
        "{script}"
    );
    assert_eq!(script.matches("core.setFailed(").count(), 1, "{script}");
    // The recovery is the stderr envelope's message, flattened to one line,
    // set only for those codes and only through core.setOutput (which writes
    // $GITHUB_OUTPUT with a random delimiter), never by a shell step.
    for needle in [
        "recovery: flat(err.message)",
        "recoveryCodes.includes(err.code)",
        "core.setOutput('recovery', r.recovery);",
        "core.setOutput('outcome', r.kind);",
    ] {
        assert!(script.contains(needle), "the report lacks {needle:?}");
    }
    assert_eq!(script.matches("core.setOutput('recovery'").count(), 1);
    assert_eq!(script.matches("core.setOutput('outcome'").count(), 1);
    // A staging failure never turns a verified undo red (the gateway is
    // restored); it is a warning, and the summary says nothing was uploaded.
    assert!(
        script.contains("const staged = str(env.IGN_STAGE) === 'success';"),
        "{script}"
    );
    assert!(
        script.contains("core.warning("),
        "an unstaged artifact is a warning: {script}"
    );
    // ign's own words reach the summary as text, never a shell.
    assert!(script.contains("fence("), "{script}");
}

/// The README documents the rollback action: every input it declares, its
/// outputs, the job result, the artifact's layout and what `release` is for.
#[test]
fn readme_documents_the_rollback_action() {
    let readme = repo_file("README.md");
    let section = readme
        .split("Inputs of the `deploy-projects-rollback` action:")
        .nth(1)
        .and_then(|t| {
            t.split("Inputs of the `deploy-projects.yml` workflow")
                .next()
        })
        .expect("the README's rollback action section");
    for name in action_input_names(&repo_file(ROLLBACK_ACTION)) {
        assert!(
            section.contains(&format!("`{name}`")),
            "the README's rollback section lacks the input {name}"
        );
    }
    for name in action_output_names(&repo_file(ROLLBACK_ACTION)) {
        assert!(
            section.contains(&format!("`{name}`")),
            "the README's rollback section lacks the output {name}"
        );
    }
    let before = readme
        .split("Inputs of the `deploy-projects-rollback` action:")
        .next()
        .expect("text before the table");
    let intro = before
        .rsplit("**Undoing an apply.**")
        .next()
        .expect("the section's introduction");
    let flat = format!("{intro} {section}")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    for needle in [
        "ign deploy projects --env <env> --rollback-run <run-id>",
        "`release` is not passed to `ign`",
        "ign-rollback-<env>[-<suffix>]-<workflow run id>-<attempt>",
        "rollback-run/run.json",
        "rollback.stdout.json",
        "rollback.stderr.json",
        "exit 6",
        "deploy_rolled_back",
        "tags_rolled_back",
        "a person must recover",
        "rollback_failed",
        "deploy_run_invalid",
        "deploy_journal_present",
        "steps.stage.outcome == 'success'",
        "removes its staging directory",
    ] {
        assert!(
            flat.contains(needle),
            "the README's rollback section lacks {needle:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// `project-ref`: pin the project checkout of every deploy action to a commit.
// ---------------------------------------------------------------------------

/// The four composite actions that check a project out, in the order the
/// README documents them.
fn project_checkout_actions() -> [(&'static str, String); 4] {
    [
        (CHECK_ACTION, repo_file(CHECK_ACTION)),
        (REHEARSE_ACTION, repo_file(REHEARSE_ACTION)),
        (APPLY_ACTION, repo_file(APPLY_ACTION)),
        (ROLLBACK_ACTION, repo_file(ROLLBACK_ACTION)),
    ]
}

/// A caller that deploys a release from a workflow that does not run on the
/// release tag holds the verified release commit and must get exactly that
/// tree. Every action that checks a project out declares an optional
/// `project-ref` (default empty); its first step refuses anything that is not
/// 40 lowercase hex before a checkout runs; it reaches the project checkout
/// as `ref:` and the shell only as step environment; and a step after the
/// checkout stops the job unless the checkout is at that commit.
#[test]
fn actions_pin_the_project_checkout_to_project_ref() {
    let mut verify_steps: Vec<(&str, String)> = Vec::new();
    for (path, text) in project_checkout_actions() {
        assert_eq!(
            input_contract(&text, "project-ref"),
            ["required: false", "default: ''"],
            "{path}: project-ref is optional and empty by default"
        );

        let steps = steps_of(&text);
        let index = |name: &str| {
            steps
                .iter()
                .position(|s| {
                    s.lines()
                        .next()
                        .is_some_and(|l| l.contains(&format!("name: {name}")))
                })
                .unwrap_or_else(|| panic!("{path}: no step {name:?}"))
        };

        // The first validation step refuses a bad ref before any checkout.
        let first = steps.first().expect("the action has steps");
        assert!(
            first.contains("      env:\n")
                && first.contains("IGN_PROJECT_REF: ${{ inputs.project-ref }}"),
            "{path}: the first step does not take project-ref as environment: {first}"
        );
        let run = run_block(first).expect("the first step runs a script");
        assert!(
            !run.contains("${{"),
            "{path}: an expression inside the first run:"
        );
        for needle in [
            "[[ \"$IGN_PROJECT_REF\" =~ ^[0-9a-f]{40}$ ]]",
            "project-ref must be empty or a 40 lowercase hex commit",
        ] {
            assert!(
                run.contains(needle),
                "{path}: the first step lacks {needle:?}: {run}"
            );
        }
        let checkout = index("Checkout project");
        assert!(
            checkout > 0,
            "{path}: the project checkout comes after the first step"
        );

        // The project checkout takes it as `ref:`; empty means the default ref
        // of the action (check, rehearse, apply) or the release tag (rollback).
        let project = step_named(&steps, "Checkout project");
        assert!(
            project.contains(
                "uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7.0.1"
            ) && project.contains("path: project"),
            "{path}: {project}"
        );
        let refs: Vec<&str> = project
            .lines()
            .map(str::trim)
            .filter(|l| l.starts_with("ref:"))
            .collect();
        assert_eq!(refs.len(), 1, "{path}: one ref: in the checkout: {project}");
        assert!(
            refs[0].contains("inputs.project-ref"),
            "{path}: the checkout's ref is {:?}",
            refs[0]
        );

        // After the checkout, before ign or anything else uses the tree.
        let verify = index("Verify project commit");
        assert_eq!(
            verify,
            checkout + 1,
            "{path}: the project commit is verified right after its checkout"
        );
        let step = &steps[verify];
        for needle in [
            "if: inputs.project-ref != ''",
            "IGN_PROJECT_REF: ${{ inputs.project-ref }}",
            "GIT_CONFIG_VALUE_0: 'false'",
        ] {
            assert!(
                step.contains(needle),
                "{path}: the verify step lacks {needle:?}"
            );
        }
        let verify_run = run_block(step).expect("the verify step runs a script");
        assert!(
            !verify_run.contains("${{"),
            "{path}: an expression inside the verify run:"
        );
        // T3b: the first step refuses a project-ref that is not 40 hex, so
        // the verify step only compares.
        for needle in [
            "have=\"$(git -C project rev-parse HEAD)\"",
            "[ \"$have\" != \"$want\" ]",
            "exit 1",
        ] {
            assert!(
                verify_run.contains(needle),
                "{path}: the verify step lacks {needle:?}: {verify_run}"
            );
        }
        verify_steps.push((path, step.trim_end().to_string()));

        // The input never reaches a shell as an expression.
        for step in &steps {
            if let Some(run) = run_block(step) {
                assert!(
                    !run.contains("inputs.project-ref"),
                    "{path}: a run: block reads the input directly:\n{run}"
                );
            }
        }
    }
    // The same verification in all four, byte for byte.
    for pair in verify_steps.windows(2) {
        assert_eq!(
            pair[0].1, pair[1].1,
            "{} and {} verify the project commit differently",
            pair[0].0, pair[1].0
        );
    }
}

/// The three actions that follow the triggering ref check it out when
/// `project-ref` is empty (no `ref:` of their own), and the rollback action
/// keeps checking out the release tag: `project-ref` replaces the tag only
/// when it is set.
#[test]
fn project_ref_empty_keeps_each_actions_own_checkout() {
    for (path, text) in project_checkout_actions() {
        let steps = steps_of(&text);
        let project = step_named(&steps, "Checkout project");
        let ref_line = project
            .lines()
            .map(str::trim)
            .find(|l| l.starts_with("ref:"))
            .unwrap_or_else(|| panic!("{path}: no ref: in the project checkout"));
        if path == ROLLBACK_ACTION {
            assert_eq!(
                ref_line,
                "ref: ${{ inputs.project-ref || format('refs/tags/{0}', inputs.release) }}",
                "the rollback checkout keeps refs/tags/<release> when project-ref is empty"
            );
        } else {
            assert_eq!(
                ref_line, "ref: ${{ inputs.project-ref }}",
                "{path}: an empty project-ref is no ref at all"
            );
            assert!(
                !project.contains("refs/tags/"),
                "{path}: the project checkout names a tag: {project}"
            );
        }
    }
}

/// The README documents `project-ref` in each action's input table and tells a
/// caller that deploys a release from a non-tag workflow to pass the release
/// commit.
#[test]
fn readme_documents_project_ref() {
    let readme = repo_file("README.md");
    let sections = [
        (
            "check",
            "Inputs of the `deploy-projects-check` action:",
            "Inputs of the `deploy-projects-apply` action:",
        ),
        (
            "apply",
            "Inputs of the `deploy-projects-apply` action:",
            "**Rehearsing before the apply.**",
        ),
        (
            "rehearse",
            "Inputs of the `deploy-projects-rehearse` action:",
            "**Undoing an apply.**",
        ),
        (
            "rollback",
            "Inputs of the `deploy-projects-rollback` action:",
            "Inputs of the `deploy-projects.yml` workflow",
        ),
    ];
    for (name, open, close) in sections {
        let section = readme
            .split(open)
            .nth(1)
            .and_then(|t| t.split(close).next())
            .unwrap_or_else(|| panic!("the README's {name} inputs table"));
        let row = section
            .lines()
            .find(|l| l.starts_with("| `project-ref` |"))
            .unwrap_or_else(|| panic!("the README's {name} table has no project-ref row"));
        assert!(
            row.contains("| no | empty |") && row.contains("40"),
            "the {name} row: {row}"
        );
    }
    let flat = readme.split_whitespace().collect::<Vec<_>>().join(" ");
    for needle in [
        "non-tag workflow",
        "pass the release commit as `project-ref`",
    ] {
        assert!(flat.contains(needle), "the README does not say {needle:?}");
    }
}

// ---------------------------------------------------------------------------
// 27-16 (D-05): `--discard-gateway-changes <REASON>`.
// ---------------------------------------------------------------------------

/// `--help` lists the flag with its `REASON` value, says what it keeps, and
/// never suggests deleting a `.git`.
#[tokio::test]
async fn git_override_flag_parses() {
    let fx = fixture();
    let server = MockServer::start().await;
    let help = run(
        &server,
        &["deploy".into(), "projects".into(), "--help".into()],
    );
    assert_eq!(help.status.code(), Some(0));
    let text = String::from_utf8_lossy(&help.stdout);
    assert!(
        text.contains("--discard-gateway-changes <REASON>"),
        "{text}"
    );
    for kept in ["refs/ign-discarded/<run-id>", "would_discard"] {
        assert!(text.contains(kept), "{kept}: {text}");
    }
    let lowered = text.to_lowercase();
    assert!(
        !lowered.contains("delete the .git") && !lowered.contains("remove the .git"),
        "the flag never suggests deleting a .git: {text}"
    );

    // With a reason it parses and the check proceeds to the gateway read.
    mount_list(&server, &["CapApp"]).await;
    mount_find_found(&server).await;
    mount_export(&server, export_zip(CODE_V1, true)).await;
    let out = run(
        &server,
        &args_with(
            &fx,
            "v1.0.0",
            &["--discard-gateway-changes", "adopt the repo"],
        ),
    );
    let data = data_of(&out);
    assert_eq!(data["action"], "record");
    assert!(data["git"].is_null(), "no .git, no git block: {data}");
    assert_only_gets(&methods(&server).await);
}

/// The override undoes nothing: clap refuses it beside `--rollback-run`
/// (usage, exit 2) before anything is contacted.
#[tokio::test]
async fn git_override_conflicts_with_rollback_run() {
    let fx = fixture();
    let server = MockServer::start().await;
    let out = run(
        &server,
        &rollback_args(
            &fx,
            "20261109T101500Z-ab12",
            &["--discard-gateway-changes", "x"],
        ),
    );
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--discard-gateway-changes") && stderr.contains("--rollback-run"),
        "{stderr}"
    );
    assert!(methods(&server).await.is_empty());
}

/// An empty reason and one over 500 characters are `invalid_input` (exit 2)
/// before any request; 500 characters pass. The reason is data: a shell
/// metacharacter reason is accepted and runs nothing.
#[tokio::test]
async fn git_override_reason_bounds() {
    let fx = fixture();
    let server = MockServer::start().await;
    let long = "x".repeat(501);
    for reason in [long.as_str(), ""] {
        let out = run(
            &server,
            &args_with(&fx, "v1.0.0", &["--discard-gateway-changes", reason]),
        );
        assert_eq!(out.status.code(), Some(2), "{} chars", reason.len());
        let err = error_of(&out);
        assert_eq!(err["error"]["code"], "invalid_input", "{err}");
        let message = err["error"]["message"].as_str().expect("message");
        assert!(message.contains("--discard-gateway-changes"), "{message}");
    }
    assert!(methods(&server).await.is_empty());

    mount_list(&server, &["CapApp"]).await;
    mount_find_found(&server).await;
    mount_export(&server, export_zip(CODE_V1, true)).await;
    let edge = "y".repeat(500);
    for reason in [edge.as_str(), "x\"; touch pwned-27-16; $(id) `id`"] {
        let out = run(
            &server,
            &args_with(&fx, "v1.0.0", &["--discard-gateway-changes", reason]),
        );
        assert_eq!(data_of(&out)["action"], "record");
    }
    assert!(!fx.repo.join("pwned-27-16").exists());
    assert!(
        !std::env::current_dir()
            .expect("cwd")
            .join("pwned-27-16")
            .exists()
    );
}

// ---------------------------------------------------------------------------
// 27-18 (D-21): `--allow-git-sync-hazards <REASON>`.
// ---------------------------------------------------------------------------

/// `--help` lists the flag with its `REASON` value and the `data.git` key a
/// check lists the hazards under.
#[tokio::test]
async fn git_hazard_flag_parses() {
    let fx = fixture();
    let server = MockServer::start().await;
    let help = run(
        &server,
        &["deploy".into(), "projects".into(), "--help".into()],
    );
    assert_eq!(help.status.code(), Some(0));
    let text = String::from_utf8_lossy(&help.stdout);
    assert!(text.contains("--allow-git-sync-hazards <REASON>"), "{text}");
    for kept in ["data.git.nodes[].hazards", "git_sync_hazard", "git.yaml"] {
        assert!(text.contains(kept), "{kept}: {text}");
    }

    // With a reason it parses and the check proceeds to the gateway read.
    mount_list(&server, &["CapApp"]).await;
    mount_find_found(&server).await;
    mount_export(&server, export_zip(CODE_V1, true)).await;
    let out = run(
        &server,
        &args_with(
            &fx,
            "v1.0.0",
            &["--allow-git-sync-hazards", "the module imports on purpose"],
        ),
    );
    let data = data_of(&out);
    assert_eq!(data["action"], "record");
    assert!(data["git"].is_null(), "no .git, no git block: {data}");
    assert_only_gets(&methods(&server).await);
}

/// The acknowledgement undoes nothing: clap refuses it beside
/// `--rollback-run` (usage, exit 2) before anything is contacted.
#[tokio::test]
async fn git_hazard_conflicts_with_rollback_run() {
    let fx = fixture();
    let server = MockServer::start().await;
    let out = run(
        &server,
        &rollback_args(
            &fx,
            "20261109T101500Z-ab12",
            &["--allow-git-sync-hazards", "x"],
        ),
    );
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--allow-git-sync-hazards") && stderr.contains("--rollback-run"),
        "{stderr}"
    );
    assert!(methods(&server).await.is_empty());
}

/// The reason is 1 to 500 characters (`invalid_input`, exit 2, before any
/// request) and data: a shell metacharacter reason is accepted and runs
/// nothing.
#[tokio::test]
async fn git_hazard_reason_bounds() {
    let fx = fixture();
    let server = MockServer::start().await;
    let long = "x".repeat(501);
    for reason in [long.as_str(), ""] {
        let out = run(
            &server,
            &args_with(&fx, "v1.0.0", &["--allow-git-sync-hazards", reason]),
        );
        assert_eq!(out.status.code(), Some(2), "{} chars", reason.len());
        let err = error_of(&out);
        assert_eq!(err["error"]["code"], "invalid_input", "{err}");
        let message = err["error"]["message"].as_str().expect("message");
        assert!(message.contains("--allow-git-sync-hazards"), "{message}");
    }
    assert!(methods(&server).await.is_empty());

    mount_list(&server, &["CapApp"]).await;
    mount_find_found(&server).await;
    mount_export(&server, export_zip(CODE_V1, true)).await;
    let reason = "x\"; touch pwned-27-18; $(id) `id`";
    let out = run(
        &server,
        &args_with(&fx, "v1.0.0", &["--allow-git-sync-hazards", reason]),
    );
    assert_eq!(data_of(&out)["action"], "record");
    assert!(!fx.repo.join("pwned-27-18").exists());
    assert!(
        !std::env::current_dir()
            .expect("cwd")
            .join("pwned-27-18")
            .exists()
    );
}

fn git_in(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=ign-test",
            "-c",
            "user.email=ign-test@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The fixture repo committed and tagged `v1.0.0`, pushed to a bare remote,
/// with the gateway's project directory a clone of that remote: a managed
/// `.git` whose HEAD is the release, so a live change makes it dirty.
fn git_managed_fixture(fx: &Fixture) {
    let remote = fx._scratch.path().join("remote.git");
    git_in(
        fx._scratch.path(),
        &[
            "init",
            "-q",
            "--bare",
            "-b",
            "main",
            remote.to_str().expect("utf-8"),
        ],
    );
    git_in(&fx.repo, &["init", "-q", "-b", "main"]);
    put(&fx.repo, ".gitignore", b".ign/\n");
    git_in(&fx.repo, &["add", "-A"]);
    git_in(&fx.repo, &["commit", "-q", "-m", "release"]);
    git_in(&fx.repo, &["tag", "v1.0.0"]);
    git_in(
        &fx.repo,
        &["remote", "add", "origin", remote.to_str().expect("utf-8")],
    );
    git_in(&fx.repo, &["push", "-q", "-u", "origin", "main", "--tags"]);
    let project = fx.data.join("projects/CapApp");
    std::fs::remove_dir_all(&project).ok();
    git_in(
        fx._scratch.path(),
        &[
            "clone",
            "-q",
            remote.to_str().expect("utf-8"),
            project.to_str().expect("utf-8"),
        ],
    );
}

/// A `git_dirty` refusal names `--discard-gateway-changes <reason>` and the
/// dirty path; with the flag the same check passes and lists
/// `data.git.would_discard`, writing nothing.
#[tokio::test]
async fn git_override_refusal_names_flag() {
    let fx = fixture();
    git_managed_fixture(&fx);
    let server = MockServer::start().await;
    mount_list(&server, &["CapApp"]).await;
    mount_find_found(&server).await;
    mount_export(&server, export_zip(CODE_V2, true)).await;

    let out = run(&server, &check_args(&fx, "dev"));
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let err = error_of(&out);
    assert_eq!(err["error"]["code"], "destructive_change_refused", "{err}");
    let message = err["error"]["message"].as_str().expect("message");
    for needle in ["git_dirty", "--discard-gateway-changes <reason>"] {
        assert!(message.contains(needle), "{needle}: {message}");
    }
    assert!(
        message.contains("ignition/script-python/cap/code.py"),
        "{message}"
    );
    assert_only_gets(&methods(&server).await);

    let out = run(
        &server,
        &args_with(
            &fx,
            "v1.0.0",
            &[
                "--discard-gateway-changes",
                "the designer edit is dropped",
                "--allow-first-change",
                "adopt the repo",
            ],
        ),
    );
    let data = data_of(&out);
    let would = &data["git"]["would_discard"];
    assert_eq!(would["dirty"], "listed", "{data}");
    assert_eq!(would["paths_count"], 1, "{data}");
    assert_eq!(would["paths"][0], "ignition/script-python/cap/code.py");
    assert!(
        data["git"]["discarded"].is_null(),
        "a check discards nothing"
    );
    assert_only_gets(&methods(&server).await);
}

/// A `git_sync_hazard` refusal names `--allow-git-sync-hazards <reason>` and
/// the hazard word; with the flag the same check passes, lists the word under
/// `data.git.nodes[].hazards` and records the reason in
/// `data.git.hazards_acknowledged`, sending GET requests only.
#[tokio::test]
async fn git_hazard_refusal_names_flag() {
    let fx = fixture();
    git_managed_fixture(&fx);
    put(
        &fx.data,
        "git.yaml",
        b"- ignition_projectName: CapApp\n  user_password: dummy-credential\n  \
          commissioning_enforceBranch: true\n",
    );
    let server = MockServer::start().await;
    mount_list(&server, &["CapApp"]).await;
    mount_find_found(&server).await;
    mount_export(&server, export_zip(CODE_V1, true)).await;

    let out = run(&server, &check_args(&fx, "dev"));
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let err = error_of(&out);
    assert_eq!(err["error"]["code"], "destructive_change_refused", "{err}");
    let message = err["error"]["message"].as_str().expect("message");
    for needle in [
        "git_sync_hazard",
        "enforce_branch",
        "--allow-git-sync-hazards <reason>",
    ] {
        assert!(message.contains(needle), "{needle}: {message}");
    }
    assert!(!message.contains("dummy-credential"), "{message}");
    assert_only_gets(&methods(&server).await);

    let out = run(
        &server,
        &args_with(
            &fx,
            "v1.0.0",
            &[
                "--allow-git-sync-hazards",
                "branch enforcement is wanted",
                "--allow-first-change",
                "adopt the repo",
            ],
        ),
    );
    let data = data_of(&out);
    assert_eq!(data["git"]["nodes"][0]["hazards"][0], "enforce_branch");
    assert_eq!(
        data["git"]["hazards_acknowledged"],
        "branch enforcement is wanted"
    );
    assert!(!data.to_string().contains("dummy-credential"), "{data}");
    assert_only_gets(&methods(&server).await);
}
