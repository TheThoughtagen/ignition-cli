//! The embedded TESTING bundle (ADOPT-04, the D2 landing) — the Jython
//! test framework + its two WebDev routes, ported OUT of
//! agentic-ignition-tooling's `scaffold-testing.sh` (1 806-line shell
//! scaffolder) into the repo as data — the `ROUTE_FILES` precedent,
//! byte-identical semantics, no shell, no Windows problem.
//!
//! ## What ships (20 members, one import)
//!
//! - `ignition/script-python/resources/testing/<module>/` — the five
//!   framework modules (runner, assertions, decorators, helpers,
//!   reporter) + `__tests__/` (the permanent smoke sentinel — the
//!   empty-suite-trap answer: discover ALWAYS has ≥1 module and
//!   `run_all` proves the chain live).
//! - `com.inductiveautomation.webdev/resources/testing/{run,tags}/` —
//!   the WebDev endpoints (`run` = discover/execute, `tags` =
//!   e2e tag fixtures; `tags` is require-auth, `run` is open at the
//!   WebDev layer like the cli routes).
//!
//! ## The relocation, retired
//!
//! The scaffolder wrote the 8.1 layout (`ignition/script-python/
//! testing/…` — modules directly under the collection) and every 8.3
//! deploy needed the relocation patch. The bundle here IS the 8.3
//! resource-folder layout (`…/script-python/resources/testing/…` —
//! live-verified on-disk spelling, 8.3.6 rig), and the runner's
//! discovery walk bases its dotted module paths on the `resources`
//! container when present (8.3) falling back to the bare collection
//! (8.1) — one walk, both layouts, no per-deploy patch.
//!
//! ## Markers (substituted at pack time, the scriptExec pattern)
//!
//! - `__IGN_CLI_PROJECT__` — the deploy project name (the runner's
//!   fallback constant + the run route's scoped-seeding lookup).
//!   Exactly 2 sites; a marker-count test pins the total.
//!
//! Source of truth for the port: `.planning/research/ADOPT-RESEARCH.md`
//! §D2 handoff (the manifest) + the extracted originals under
//! `webdev/testing/` (this repo now owns them; the scaffolder is
//! retired for ign workflows).

/// The testing bundle — `(zip_member_path, contents)` pairs, the
/// Designer-native 8.3 layout. Members are packed AFTER
/// [`super::ROUTE_FILES`] by
/// [`crate::client::webdev::build_deploy_zip`] when testing rides the
/// deploy.
pub const TESTING_FILES: &[(&str, &str)] = &[
    // --- The Jython framework (ignition/script-python) ---------------
    (
        "ignition/script-python/resources/testing/runner/code.py",
        include_str!(
            "../../webdev/testing/ignition/script-python/resources/testing/runner/code.py"
        ),
    ),
    (
        "ignition/script-python/resources/testing/runner/resource.json",
        include_str!(
            "../../webdev/testing/ignition/script-python/resources/testing/runner/resource.json"
        ),
    ),
    (
        "ignition/script-python/resources/testing/assertions/code.py",
        include_str!(
            "../../webdev/testing/ignition/script-python/resources/testing/assertions/code.py"
        ),
    ),
    (
        "ignition/script-python/resources/testing/assertions/resource.json",
        include_str!(
            "../../webdev/testing/ignition/script-python/resources/testing/assertions/resource.json"
        ),
    ),
    (
        "ignition/script-python/resources/testing/decorators/code.py",
        include_str!(
            "../../webdev/testing/ignition/script-python/resources/testing/decorators/code.py"
        ),
    ),
    (
        "ignition/script-python/resources/testing/decorators/resource.json",
        include_str!(
            "../../webdev/testing/ignition/script-python/resources/testing/decorators/resource.json"
        ),
    ),
    (
        "ignition/script-python/resources/testing/helpers/code.py",
        include_str!(
            "../../webdev/testing/ignition/script-python/resources/testing/helpers/code.py"
        ),
    ),
    (
        "ignition/script-python/resources/testing/helpers/resource.json",
        include_str!(
            "../../webdev/testing/ignition/script-python/resources/testing/helpers/resource.json"
        ),
    ),
    (
        "ignition/script-python/resources/testing/reporter/code.py",
        include_str!(
            "../../webdev/testing/ignition/script-python/resources/testing/reporter/code.py"
        ),
    ),
    (
        "ignition/script-python/resources/testing/reporter/resource.json",
        include_str!(
            "../../webdev/testing/ignition/script-python/resources/testing/reporter/resource.json"
        ),
    ),
    // The smoke sentinel — the empty-suite-trap answer.
    (
        "ignition/script-python/resources/testing/__tests__/code.py",
        include_str!(
            "../../webdev/testing/ignition/script-python/resources/testing/__tests__/code.py"
        ),
    ),
    (
        "ignition/script-python/resources/testing/__tests__/resource.json",
        include_str!(
            "../../webdev/testing/ignition/script-python/resources/testing/__tests__/resource.json"
        ),
    ),
    // --- The WebDev routes --------------------------------------------
    (
        "com.inductiveautomation.webdev/resources/testing/run/doPost.py",
        include_str!(
            "../../webdev/testing/com.inductiveautomation.webdev/resources/testing/run/doPost.py"
        ),
    ),
    (
        "com.inductiveautomation.webdev/resources/testing/run/config.json",
        include_str!(
            "../../webdev/testing/com.inductiveautomation.webdev/resources/testing/run/config.json"
        ),
    ),
    (
        "com.inductiveautomation.webdev/resources/testing/run/resource.json",
        include_str!(
            "../../webdev/testing/com.inductiveautomation.webdev/resources/testing/run/resource.json"
        ),
    ),
    (
        "com.inductiveautomation.webdev/resources/testing/tags/doPost.py",
        include_str!(
            "../../webdev/testing/com.inductiveautomation.webdev/resources/testing/tags/doPost.py"
        ),
    ),
    (
        "com.inductiveautomation.webdev/resources/testing/tags/config.json",
        include_str!(
            "../../webdev/testing/com.inductiveautomation.webdev/resources/testing/tags/config.json"
        ),
    ),
    (
        "com.inductiveautomation.webdev/resources/testing/tags/resource.json",
        include_str!(
            "../../webdev/testing/com.inductiveautomation.webdev/resources/testing/tags/resource.json"
        ),
    ),
];

/// The deploy-time project marker (the `__IGN_CLI_SECRET__` pattern).
pub(crate) const PROJECT_MARKER: &str = "__IGN_CLI_PROJECT__";

/// The total marker count across the bundle — the pack substitution
/// replaces every one; this pin makes an accidental template edit
/// (adding or removing a marker) a test failure, not a runtime
/// `PLACEHOLDER` on a gateway.
pub(crate) const PROJECT_MARKER_COUNT: usize = 2;

/// The testing bundle's route folder names (URL space:
/// `/system/webdev/<project>/testing/<route>`).
pub const TESTING_ROUTES: &[&str] = &["run", "tags"];

/// Where the framework's script package sits inside the bundle.
const FRAMEWORK_PREFIX: &str = "ignition/script-python/resources/";

/// The framework alone — the `testing` script package, no WebDev
/// routes — as `(path relative to resources/, contents)`, so paths
/// start `testing/`. This is what the release zip carries and what
/// the Git module vendors.
pub fn framework_files() -> Vec<(&'static str, &'static str)> {
    TESTING_FILES
        .iter()
        .filter_map(|(path, contents)| {
            path.strip_prefix(FRAMEWORK_PREFIX)
                .filter(|rel| rel.starts_with("testing/"))
                .map(|rel| (rel, *contents))
        })
        .collect()
}

/// The framework version: the runner's `FRAMEWORK_VERSION = "x.y.z"`.
pub fn framework_version() -> &'static str {
    let runner = framework_files()
        .into_iter()
        .find(|(path, _)| *path == "testing/runner/code.py")
        .map(|(_, contents)| contents)
        .expect("the runner is in the bundle");
    runner
        .lines()
        .find_map(|line| line.strip_prefix("FRAMEWORK_VERSION = \""))
        .and_then(|rest| rest.strip_suffix('"'))
        .expect("the runner declares FRAMEWORK_VERSION")
}

/// The bundled framework's content hash (see [`framework_hash_of`]).
pub fn framework_hash() -> String {
    framework_hash_of(&framework_files())
}

/// Content hash of a framework file set: lowercase hex SHA-256 of the
/// concatenation, over files sorted by relative path, of
/// `"<relpath>\n<lowercase hex sha256 of the file bytes>\n"`.
/// The Git module re-implements this byte-for-byte to check its
/// vendored copy; change it only together with that check.
pub fn framework_hash_of(files: &[(&str, &str)]) -> String {
    use sha2::{Digest, Sha256};
    let hex = |bytes: &[u8]| -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    };
    let mut sorted: Vec<&(&str, &str)> = files.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(b.0));
    let mut manifest = String::new();
    for (path, contents) in sorted {
        manifest.push_str(path);
        manifest.push('\n');
        manifest.push_str(&hex(contents.as_bytes()));
        manifest.push('\n');
    }
    hex(manifest.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::{
        PROJECT_MARKER, PROJECT_MARKER_COUNT, TESTING_FILES, TESTING_ROUTES, framework_files,
        framework_hash, framework_hash_of, framework_version,
    };
    use sha2::{Digest, Sha256};

    fn hex_sha256(bytes: &[u8]) -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    /// The version ign reports is the runner's own constant.
    #[test]
    fn framework_version_matches_runner_constant() {
        assert_eq!(framework_version(), "2.0.1");
    }

    /// 64 lowercase hex chars, the same on every call.
    #[test]
    fn framework_hash_is_stable_hex64() {
        let hash = framework_hash();
        assert_eq!(hash.len(), 64);
        assert!(
            hash.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
        assert_eq!(hash, framework_hash());
    }

    /// The documented algorithm, by hand: sorted by relative path,
    /// `"<relpath>\n<sha256 hex of bytes>\n"` concatenated, sha256 hex.
    /// The Git module re-implements this; the vector pins it.
    #[test]
    fn framework_hash_known_vector() {
        let manual = hex_sha256(
            format!(
                "testing/a/code.py\n{}\ntesting/b/code.py\n{}\n",
                hex_sha256(b"x"),
                hex_sha256(b"y")
            )
            .as_bytes(),
        );
        let files = [("testing/b/code.py", "y"), ("testing/a/code.py", "x")];
        assert_eq!(framework_hash_of(&files), manual, "order-independent input");
    }

    /// The framework is the script package only: no WebDev routes,
    /// paths relative to `resources/` (zip root `testing/`).
    #[test]
    fn framework_files_excludes_webdev_routes() {
        let files = framework_files();
        assert_eq!(files.len(), 12, "6 modules x (code.py + resource.json)");
        assert!(files.iter().all(|(path, _)| path.starts_with("testing/")));
        assert!(
            files
                .iter()
                .any(|(path, _)| *path == "testing/runner/code.py")
        );
    }

    /// The bundle carries exactly the pinned marker count — the
    /// substitution contract (every marker replaced at pack).
    #[test]
    fn project_marker_count_is_pinned() {
        let total: usize = TESTING_FILES
            .iter()
            .map(|(_, contents)| contents.matches(PROJECT_MARKER).count())
            .sum();
        assert_eq!(
            total, PROJECT_MARKER_COUNT,
            "a testing-bundle edit moved the __IGN_CLI_PROJECT__ marker count"
        );
    }

    /// The bundle is complete: 20 members, both route folders, all six
    /// script modules — the D2 manifest pinned.
    #[test]
    fn bundle_manifest_is_pinned() {
        assert_eq!(TESTING_FILES.len(), 18, "18 members: 12 script + 6 route");
        for route in TESTING_ROUTES {
            let prefix = format!("com.inductiveautomation.webdev/resources/testing/{route}/");
            let files = TESTING_FILES
                .iter()
                .filter(|(name, _)| name.starts_with(&prefix))
                .count();
            assert_eq!(
                files, 3,
                "route {route} carries its 3 files (POST-only - the two-method config does not register on 8.3)"
            );
        }
        for module in [
            "runner",
            "assertions",
            "decorators",
            "helpers",
            "reporter",
            "__tests__",
        ] {
            let path = format!("ignition/script-python/resources/testing/{module}/code.py");
            assert!(
                TESTING_FILES.iter().any(|(name, _)| *name == path),
                "module {module} present"
            );
        }
    }

    /// The runner ships the 8.3 walk (the resources-container base with
    /// the 8.1 fallback) — the relocation patch, retired IN the source.
    #[test]
    fn runner_carries_the_dual_layout_walk() {
        let runner = TESTING_FILES
            .iter()
            .find(|(name, _)| *name == "ignition/script-python/resources/testing/runner/code.py")
            .map(|(_, contents)| *contents)
            .expect("runner present");
        assert!(runner.contains("resources_path = File(script_path, \"resources\")"));
        assert!(
            runner.contains("base = resources_path if resources_path.exists() else script_path")
        );
    }
}
