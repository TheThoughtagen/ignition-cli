//! The conformance table every `ApplyHost` must pass (Phase 23, D-01).
//!
//! `scenarios()` is host-agnostic data: each row is a name and an async body
//! that drives a [`Ctx`] (a host plus the data directory it works on) and
//! asserts on the files it finds. The local host runs every row here
//! (`conformance_local_<row>`); the POSIX script host (23-06, unix) and the
//! PowerShell script host (23-20, windows) supply another `Ctx` and run the
//! same rows (`conformance_sh_<row>`, `conformance_ps_<row>`).

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use tokio::sync::Notify;

mod common;
use common::faulty_host::FaultyHost;

use ignition_core::deploy::apply::fingerprint::{LEDGER_KEY, fingerprint};
use ignition_core::deploy::apply::host::{ApplyHost, BatchReport, BatchSpec, DeleteOp, WriteOp};
use ignition_core::deploy::apply::journal::{Journal, JournalPhase};
use ignition_core::deploy::apply::record::{RecordState, RunRecord, TouchedEntry};
use ignition_core::deploy::apply::run_store::RunId;
use ignition_core::deploy::layout::RelPath;
use ignition_core::deploy::ledger::Ledger;
use ignition_core::deploy::transport::local::{ApplyFault, LocalFsTransport};
#[cfg(any(unix, windows))]
use ignition_core::deploy::transport::process::TokioProcessRunner;
#[cfg(any(unix, windows))]
use ignition_core::deploy::transport::remote::RemoteShell;
#[cfg(any(unix, windows))]
use ignition_core::deploy::transport::sftp::SftpTransport;
#[cfg(unix)]
use ignition_core::deploy::transport::sftp::posix_root;
#[cfg(windows)]
use ignition_core::deploy::transport::sftp::windows_sftp_root;
use ignition_core::deploy::tree::{RenderedTree, sha256_hex};

const GW: &str = "conf-gw";
const MODE: &str = "dev";
const RUN: &str = "20261016T100000Z-aaaaaa";
const HASH: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// One conformance row.
pub struct Scenario {
    pub name: &'static str,
    pub run: for<'a> fn(&'a Ctx) -> Pin<Box<dyn Future<Output = ()> + 'a>>,
}

macro_rules! row {
    ($name:ident) => {
        Scenario {
            name: stringify!($name),
            run: |ctx| Box::pin($name(ctx)),
        }
    };
}

/// Every row. A host passes when each one passes against it.
pub fn scenarios() -> Vec<Scenario> {
    vec![
        row!(add_one_file),
        row!(fingerprint_is_read_only),
        row!(finalize_removes_journal_and_staging_keeps_snapshot),
        row!(discard_interrupted_touches_no_collection_file),
        row!(fetch_snapshot_copies_with_hashes),
        row!(read_record_absent_is_none),
        row!(probe_reports_writable_without_touching_the_collection),
        row!(replace_file),
        row!(delete_file_and_emptied_dirs),
        row!(delete_emptying_a_pair_tag_type_removes_its_type_folder),
        row!(restore_removes_a_created_pair_tag_type_folder),
        row!(ledger_swap_and_restore),
        row!(pre_image_mismatch_aborts_before_any_move),
        row!(journal_present_refuses),
        row!(self_move_refused),
        row!(gateway_owned_file_refused),
        row!(directory_where_file_goes_is_stale),
        row!(symlinked_target_dir_is_refused),
        row!(restore_twice_is_idempotent),
        // quick 261102-cef (A2): `.core/` keys in config/resources/core
        row!(core_migrate_mode_unit_in_one_commit),
        row!(core_restore_migration_puts_mode_back),
        row!(core_replace_checks_pre_image),
        row!(core_delete_keeps_core_type_folder),
        row!(core_root_absent_never_created),
        row!(core_key_outside_tag_types_refused),
        row!(core_probe_checks_core_root),
        // quick 261103-ell: F4 and F5
        row!(core_restore_created_only_without_core_root),
        row!(core_probe_refuses_unsafe_type_folder),
        // quick 261104-7cy: C5-C8
        row!(core_probe_walks_every_folder_on_a_touched_path),
    ]
}

/// A host and the data directory it works on.
pub struct Ctx {
    pub host: Box<dyn ApplyHost>,
    pub data: tempfile::TempDir,
}

/// What a batch needs: the spec and the rendered tree.
pub struct Batch {
    pub spec: BatchSpec,
    pub tree: RenderedTree,
}

impl Ctx {
    /// A local host over a fresh gateway data directory whose mode
    /// collection exists and is empty.
    pub fn local() -> Ctx {
        let data = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(data.path().join("config/resources").join(MODE))
            .expect("collection");
        let host = LocalFsTransport::new(data.path().to_path_buf(), "nodes.conf")
            .with_apply(GW, MODE)
            .expect("apply host");
        Ctx {
            host: Box::new(host),
            data,
        }
    }

    /// The POSIX script host over ssh, driven through the local `sftp-server`
    /// and a local `sh` (the `local_exec` seam): the same gateway data
    /// directory shape as [`Ctx::local`], with the account home being the data
    /// directory so `ign-deploy` lands where the rows look for it.
    #[cfg(unix)]
    pub fn sh() -> Ctx {
        let data = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(data.path().join("config/resources").join(MODE))
            .expect("collection");
        let host = sh_host(data.path());
        Ctx {
            host: Box::new(host),
            data,
        }
    }

    /// The PowerShell script host, driven through the Win32-OpenSSH
    /// `sftp-server.exe` of the runner and the local `cmd /C powershell` (the
    /// `local_exec` seam): the same gateway data directory shape as
    /// [`Ctx::local`], with the account home being the data directory so
    /// `ign-deploy` lands where the rows look for it.
    #[cfg(windows)]
    pub fn ps() -> Ctx {
        let data = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(data.path().join("config/resources").join(MODE))
            .expect("collection");
        let host = ps_host(data.path());
        Ctx {
            host: Box::new(host),
            data,
        }
    }

    /// A local host as [`Ctx::local`] with `fault` injected.
    pub fn local_faulty(fault: ApplyFault) -> Ctx {
        let data = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(data.path().join("config/resources").join(MODE))
            .expect("collection");
        let host = LocalFsTransport::new(data.path().to_path_buf(), "nodes.conf")
            .with_apply(GW, MODE)
            .expect("apply host")
            .with_apply_fault(fault);
        Ctx {
            host: Box::new(host),
            data,
        }
    }

    /// A second local host over the same data directory, with no fault.
    pub fn clean_host(&self) -> LocalFsTransport {
        LocalFsTransport::new(self.root().to_path_buf(), "nodes.conf")
            .with_apply(GW, MODE)
            .expect("apply host")
    }

    pub fn root(&self) -> &Path {
        self.data.path()
    }

    pub fn collection(&self) -> PathBuf {
        self.root().join("config/resources").join(MODE)
    }

    pub fn deploy_dir(&self) -> PathBuf {
        self.root().join("ign-deploy").join(GW).join(MODE)
    }

    /// Write `bytes` at `rel` in the collection (parents created).
    pub fn seed(&self, rel: &str, bytes: &[u8]) {
        let path = self.collection().join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
        std::fs::write(path, bytes).expect("seed");
    }

    /// `config/resources/core` (quick 261102-cef).
    pub fn core_root(&self) -> PathBuf {
        self.root().join("config/resources/core")
    }

    /// Write `bytes` at `rel` in `core` (parents, `core` included, created).
    pub fn seed_core(&self, rel: &str, bytes: &[u8]) {
        let path = self.core_root().join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
        std::fs::write(path, bytes).expect("seed");
    }

    /// Every file of `core`: path to SHA-256.
    pub fn core_listing(&self) -> BTreeMap<String, String> {
        listing_of(&self.core_root())
    }

    /// Every file of the collection: path to SHA-256.
    pub fn listing(&self) -> BTreeMap<String, String> {
        listing_of(&self.collection())
    }
}

/// Every file below `root`: path to SHA-256.
fn listing_of(root: &Path) -> BTreeMap<String, String> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        let Ok(read) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in read {
            let entry = entry.expect("entry");
            let path = entry.path();
            let kind = entry.file_type().expect("type");
            if kind.is_dir() {
                walk(base, &path, out);
            } else {
                let rel = path.strip_prefix(base).expect("prefix");
                out.insert(
                    rel.to_str().expect("utf8").replace('\\', "/"),
                    sha256_hex(&std::fs::read(&path).expect("read")),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

impl Ctx {
    pub fn ledger_bytes(&self) -> Option<Vec<u8>> {
        std::fs::read(self.deploy_dir().join("ledger.json")).ok()
    }

    pub fn journal(&self) -> Option<Journal> {
        let bytes = std::fs::read(self.deploy_dir().join("journal.json")).ok()?;
        Some(Journal::parse("journal.json", &bytes, GW, MODE).expect("journal parses"))
    }

    pub fn snapshot_dir(&self, run: &str) -> PathBuf {
        self.deploy_dir().join("snapshots").join(run)
    }

    pub fn staging_dir(&self, run: &str) -> PathBuf {
        self.deploy_dir().join("staging").join(run)
    }

    pub fn record(&self, run: &str) -> Option<RunRecord> {
        let bytes = std::fs::read(self.snapshot_dir(run).join("record.json")).ok()?;
        Some(RunRecord::parse("record.json", &bytes, GW, MODE).expect("record parses"))
    }

    /// The live hash of the apply key `key` now: a `.core/` key is read in
    /// `core`, a bare one in the mode collection.
    fn live_of(&self, key: &str) -> Option<String> {
        match key.strip_prefix(".core/") {
            Some(rest) => self.core_listing().get(rest).cloned(),
            None => self.listing().get(key).cloned(),
        }
    }

    /// A batch for `run` made against the files as they are now: each
    /// write's and delete's `pre` is the live hash, the ledger's pre is the
    /// live ledger's. A `.core/` key (quick 261102-cef) is read in `core`, and
    /// its bytes sit in the tree at its collection path, as the render's do.
    pub fn batch(
        &self,
        run: &str,
        writes: &[(&str, &[u8])],
        deletes: &[&str],
        ledger: Option<&[u8]>,
    ) -> Batch {
        let mut tree = RenderedTree::default();
        let mut write_ops = Vec::new();
        for (path, bytes) in writes {
            let rel = RelPath::new(path).expect("rel");
            let rendered = RelPath::new(path.strip_prefix(".core/").unwrap_or(path)).expect("rel");
            tree.files.insert(rendered, bytes.to_vec());
            write_ops.push(WriteOp {
                path: rel,
                sha256: sha256_hex(bytes),
                pre: self.live_of(path),
            });
        }
        write_ops.sort_by(|a, b| a.path.as_str().as_bytes().cmp(b.path.as_str().as_bytes()));
        let mut delete_ops: Vec<DeleteOp> = deletes
            .iter()
            .map(|path| DeleteOp {
                path: RelPath::new(path).expect("rel"),
                pre: self.live_of(path).expect("a delete names a live file"),
            })
            .collect();
        delete_ops.sort_by(|a, b| a.path.as_str().as_bytes().cmp(b.path.as_str().as_bytes()));
        let ledger_pre = self.ledger_bytes().map(|b| sha256_hex(&b));

        let mut touched: Vec<TouchedEntry> = write_ops
            .iter()
            .map(|w| TouchedEntry {
                path: w.path.as_str().to_string(),
                pre_sha256: w.pre.clone(),
                post_sha256: Some(w.sha256.clone()),
            })
            .chain(delete_ops.iter().map(|d| TouchedEntry {
                path: d.path.as_str().to_string(),
                pre_sha256: Some(d.pre.clone()),
                post_sha256: None,
            }))
            .collect();
        if let Some(bytes) = ledger {
            touched.push(TouchedEntry {
                path: LEDGER_KEY.to_string(),
                pre_sha256: ledger_pre.clone(),
                post_sha256: Some(sha256_hex(bytes)),
            });
        }
        touched.sort_by(|a, b| a.path.as_bytes().cmp(b.path.as_bytes()));
        let pre_map: BTreeMap<String, Option<String>> = touched
            .iter()
            .map(|e| (e.path.clone(), e.pre_sha256.clone()))
            .collect();
        let pre_fingerprint = fingerprint(&pre_map);
        let journal = Journal {
            schema_version: 1,
            run_id: run.to_string(),
            gateway: GW.to_string(),
            mode: MODE.to_string(),
            phase: JournalPhase::Snapshotting,
            pre_fingerprint: pre_fingerprint.clone(),
            touched: touched.iter().map(|e| e.path.clone()).collect(),
        };
        let record = RunRecord {
            schema_version: 1,
            run_id: run.to_string(),
            gateway: GW.to_string(),
            mode: MODE.to_string(),
            render_sha256: HASH.to_string(),
            plan_sha256: HASH.to_string(),
            state: RecordState::Applying,
            rolled_back_by: None,
            touched,
            pre_fingerprint,
            post_fingerprint: None,
        };
        Batch {
            spec: BatchSpec {
                run_id: RunId::parse(run).expect("run id"),
                gateway: GW.to_string(),
                mode: MODE.to_string(),
                writes: write_ops,
                deletes: delete_ops,
                ledger_new: ledger.map(<[u8]>::to_vec),
                ledger_pre,
                journal,
                record,
                commit_budget_s: None,
            },
            tree,
        }
    }

    /// `prepare` then `commit` of `batch`.
    pub async fn apply(&self, batch: &Batch) -> BatchReport {
        let prepared = self
            .host
            .prepare(&batch.spec, &batch.tree)
            .await
            .expect("prepare");
        self.host.commit(&prepared).await.expect("commit")
    }
}

/// An `SftpTransport` over `root` as the data directory and the account home.
#[cfg(unix)]
pub fn sh_host(root: &Path) -> SftpTransport {
    sh_host_with(root, Arc::new(TokioProcessRunner))
}

/// [`sh_host`] whose processes run through `runner`.
#[cfg(unix)]
pub fn sh_host_with(
    root: &Path,
    runner: Arc<dyn ignition_core::deploy::transport::process::ProcessRunner>,
) -> SftpTransport {
    let shell = RemoteShell::local_sftp_server(
        &common::sftp_server::sftp_server_path(),
        runner,
        std::time::Duration::from_secs(120),
    )
    .local_exec();
    let data_dir = posix_root(&root.display().to_string()).expect("posix root");
    SftpTransport::new(shell, data_dir.clone(), "nodes.sh")
        .with_home(&data_dir)
        .with_apply(GW, MODE)
        .expect("apply host")
}

/// An `SftpTransport` for a Windows node over `root` as the data directory and
/// the account home: sftp to the runner's own `sftp-server.exe`, the script
/// through the local `cmd /C powershell`.
#[cfg(windows)]
pub fn ps_host(root: &Path) -> SftpTransport {
    let shell = RemoteShell::local_sftp_server(
        &common::sftp_server::sftp_server_path(),
        Arc::new(TokioProcessRunner),
        std::time::Duration::from_secs(120),
    )
    .local_exec();
    let data_dir = windows_sftp_root(&root.display().to_string()).expect("windows sftp root");
    SftpTransport::new_windows(shell, data_dir.clone(), "nodes.ps")
        .with_home(&data_dir)
        .with_apply(GW, MODE)
        .expect("apply host")
}

/// A ledger for the test gateway that lists `files`.
pub fn ledger_bytes(run: &str, files: &[&str]) -> Vec<u8> {
    Ledger {
        schema_version: 1,
        gateway: GW.to_string(),
        mode: MODE.to_string(),
        render_sha256: HASH.to_string(),
        run_id: run.to_string(),
        files: files.iter().map(|f| (*f).to_string()).collect(),
    }
    .to_bytes()
}

// ---- rows ----------------------------------------------------------------

const FILE_A: &str = "ignition/tag-provider/default/config.json";

/// One new file and a first ledger are committed under a journal and a
/// snapshot, then restored to exactly the pre-run listing.
async fn add_one_file(c: &Ctx) {
    let before = c.listing();
    let ledger = ledger_bytes(RUN, &[FILE_A]);
    let batch = c.batch(RUN, &[(FILE_A, br#"{"a":1}"#)], &[], Some(&ledger));
    let report = c.apply(&batch).await;

    assert_eq!(report.phase, JournalPhase::Written, "{report:?}");
    assert!(!report.stale && report.failure.is_none(), "{report:?}");
    assert_eq!(report.moved, vec![0]);
    let after = c.listing();
    assert_eq!(after.get(FILE_A), Some(&sha256_hex(br#"{"a":1}"#)));
    assert_eq!(c.journal().expect("journal").phase, JournalPhase::Written);
    let record = c.record(RUN).expect("record.json");
    assert_eq!(record.state, RecordState::Applying);
    let entry = record
        .touched
        .iter()
        .find(|e| e.path == FILE_A)
        .expect("entry");
    assert_eq!(entry.pre_sha256, None, "the file did not exist before");
    assert_eq!(c.ledger_bytes().as_deref(), Some(ledger.as_slice()));
    Ledger::parse("ledger.json", &c.ledger_bytes().expect("ledger"), GW, MODE)
        .expect("ledger parses");

    let restored = c.host.restore(&record).await.expect("restore");
    assert!(restored.failure.is_none(), "{restored:?}");
    assert_eq!(c.listing(), before, "restore returns the pre-run listing");
    assert_eq!(c.ledger_bytes(), None, "the first ledger is removed");
    assert_eq!(c.journal().expect("journal").phase, JournalPhase::Restoring);
    assert!(c.snapshot_dir(RUN).is_dir(), "the snapshot stays");
}

const FILE_B: &str = "ignition/tag-provider/default/other.json";

/// Every entry of the collection, directories included, so a stray directory
/// or temp file shows.
fn tree_names(dir: &Path) -> Vec<String> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) {
        let Ok(read) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in read {
            let path = entry.expect("entry").path();
            out.push(
                path.strip_prefix(base)
                    .expect("prefix")
                    .display()
                    .to_string()
                    .replace('\\', "/"),
            );
            if path.is_dir() {
                walk(base, &path, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

/// The path with every `/` turned into `\`. `mklink` reads a `/` as the start
/// of a switch, so a junction's paths go native (quick 261104-ava, W1).
fn native_path(p: &Path) -> String {
    p.display().to_string().replace('/', "\\")
}

/// Makes `link` a junction to `target` with `cmd /C mklink /J`, both paths
/// native (quick 261104-ava, W1).
#[cfg(windows)]
fn make_junction(link: &Path, target: &Path) {
    let made = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(native_path(link))
        .arg(native_path(target))
        .output()
        .expect("mklink");
    assert!(made.status.success(), "mklink /J: {made:?}");
}

/// A junction's paths reach `mklink` with backslashes only (quick 261104-ava,
/// W1).
#[test]
fn native_path_uses_backslashes_only() {
    assert_eq!(
        native_path(Path::new("C:\\Temp\\x/config/resources/core/ignition")),
        "C:\\Temp\\x\\config\\resources\\core\\ignition"
    );
    assert_eq!(native_path(Path::new("C:\\Temp\\x")), "C:\\Temp\\x");
}

/// `fingerprint` reports each path's live hash, `None` for an absent path and
/// the ledger by its key, and changes nothing.
async fn fingerprint_is_read_only(c: &Ctx) {
    c.seed(FILE_A, b"one");
    c.seed(FILE_B, b"two");
    let before = (c.listing(), tree_names(c.root()));
    let paths = vec![
        FILE_A.to_string(),
        "ignition/tag-provider/default/absent.json".to_string(),
        LEDGER_KEY.to_string(),
    ];
    let got = c.host.fingerprint(&paths).await.expect("fingerprint");
    assert_eq!(got.get(FILE_A), Some(&Some(sha256_hex(b"one"))));
    assert_eq!(
        got.get("ignition/tag-provider/default/absent.json"),
        Some(&None)
    );
    assert_eq!(got.get(LEDGER_KEY), Some(&None), "no ledger yet");
    assert_eq!((c.listing(), tree_names(c.root())), before);

    // A directory where a file should be is an error, never `None`.
    let err = c
        .host
        .fingerprint(&["ignition/tag-provider/default".to_string()])
        .await
        .expect_err("a two-component path is not a collection path");
    assert_eq!(err.code(), "transport_failed", "{err}");
    std::fs::create_dir_all(
        c.collection()
            .join("ignition/tag-provider/dirnamed/config.json"),
    )
    .expect("dir");
    let err = c
        .host
        .fingerprint(&["ignition/tag-provider/dirnamed/config.json".to_string()])
        .await
        .expect_err("a directory is not a regular file");
    assert_eq!(err.code(), "transport_failed", "{err}");

    // With a ledger on disk it is reported by its hash.
    let ledger = ledger_bytes(RUN, &[FILE_A]);
    std::fs::create_dir_all(c.deploy_dir()).expect("deploy dir");
    std::fs::write(c.deploy_dir().join("ledger.json"), &ledger).expect("ledger");
    let got = c
        .host
        .fingerprint(&[LEDGER_KEY.to_string()])
        .await
        .expect("fingerprint");
    assert_eq!(got.get(LEDGER_KEY), Some(&Some(sha256_hex(&ledger))));
}

/// `finalize` installs the final record and removes the journal and this
/// run's staging; the snapshot stays.
async fn finalize_removes_journal_and_staging_keeps_snapshot(c: &Ctx) {
    let ledger = ledger_bytes(RUN, &[FILE_A]);
    let batch = c.batch(RUN, &[(FILE_A, b"x")], &[], Some(&ledger));
    let report = c.apply(&batch).await;
    assert_eq!(report.phase, JournalPhase::Written);
    assert!(
        c.staging_dir(RUN).is_dir(),
        "staging exists before finalize"
    );
    assert!(c.journal().is_some());

    let mut record = c.record(RUN).expect("record");
    record.state = RecordState::Applied;
    let post: BTreeMap<String, Option<String>> = record.post_map();
    record.post_fingerprint = Some(fingerprint(&post));
    c.host.finalize(&record).await.expect("finalize");

    assert!(c.journal().is_none(), "the journal is gone");
    assert!(
        !c.staging_dir(RUN).exists(),
        "the staging directory is gone"
    );
    assert!(c.snapshot_dir(RUN).is_dir(), "the snapshot stays");
    assert_eq!(c.record(RUN).expect("record").state, RecordState::Applied);
    assert!(
        c.listing().contains_key(FILE_A),
        "the collection is untouched"
    );
}

/// `discard_interrupted` drops a run that never moved a file and touches
/// nothing in the collection; it refuses a run that may have.
async fn discard_interrupted_touches_no_collection_file(c: &Ctx) {
    c.seed(FILE_A, b"live");
    let ledger = ledger_bytes(RUN, &[FILE_A]);
    let batch = c.batch(RUN, &[(FILE_A, b"new")], &[], Some(&ledger));
    // An interrupted run before its first move: staged, journal at ready,
    // snapshot started.
    let prepared = c
        .host
        .prepare(&batch.spec, &batch.tree)
        .await
        .expect("prepare");
    std::fs::copy(
        c.staging_dir(RUN).join("journal.ready.json"),
        c.deploy_dir().join("journal.json"),
    )
    .expect("journal");
    std::fs::create_dir_all(c.snapshot_dir(RUN).join("files")).expect("snapshot");
    let _ = prepared;
    let before = (c.listing(), tree_names(&c.collection()));

    c.host
        .discard_interrupted(&batch.spec.run_id)
        .await
        .expect("discard");
    assert!(c.journal().is_none());
    assert!(!c.snapshot_dir(RUN).exists());
    assert!(!c.staging_dir(RUN).exists());
    assert_eq!((c.listing(), tree_names(&c.collection())), before);
    assert_eq!(c.ledger_bytes(), None, "the ledger is not touched");

    // A run whose journal says writing may have moved files: refused.
    let batch = c.batch(RUN, &[(FILE_A, b"new")], &[], None);
    let report = c.apply(&batch).await;
    assert_eq!(report.phase, JournalPhase::Written);
    let err = c
        .host
        .discard_interrupted(&batch.spec.run_id)
        .await
        .expect_err("a written run is restored, not discarded");
    assert_eq!(err.code(), "deploy_run_invalid", "{err}");
    assert!(c.journal().is_some() && c.snapshot_dir(RUN).is_dir());
}

/// `fetch_snapshot` copies the snapshot to the runner with each file's hash,
/// owner-only on unix.
async fn fetch_snapshot_copies_with_hashes(c: &Ctx) {
    c.seed(FILE_A, b"old a");
    let prior = ledger_bytes("20261015T100000Z-bbbbbb", &[FILE_A]);
    std::fs::create_dir_all(c.deploy_dir()).expect("deploy dir");
    std::fs::write(c.deploy_dir().join("ledger.json"), &prior).expect("ledger");
    let next = ledger_bytes(RUN, &[FILE_A, FILE_B]);
    let batch = c.batch(
        RUN,
        &[(FILE_A, b"new a"), (FILE_B, b"new b")],
        &[],
        Some(&next),
    );
    let report = c.apply(&batch).await;
    assert_eq!(report.phase, JournalPhase::Written, "{report:?}");

    let dest = tempfile::tempdir().expect("dest");
    let hashes = c
        .host
        .fetch_snapshot(&batch.spec.run_id, dest.path())
        .await
        .expect("fetch");
    let copy = dest.path().join("snapshot");
    let old = std::fs::read(copy.join("files").join(FILE_A)).expect("pre-image");
    assert_eq!(old, b"old a");
    assert_eq!(
        std::fs::read(copy.join("ledger.json")).expect("ledger"),
        prior
    );
    assert!(copy.join("record.json").is_file());
    assert!(
        !copy.join("files").join(FILE_B).exists(),
        "a new file has no pre-image"
    );
    assert_eq!(
        hashes.get(&format!("files/{FILE_A}")),
        Some(&sha256_hex(b"old a"))
    );
    assert_eq!(hashes.get("ledger.json"), Some(&sha256_hex(&prior)));
    assert!(hashes.contains_key("record.json"));
    assert_eq!(hashes.len(), 3, "{hashes:?}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for rel in [
            format!("files/{FILE_A}"),
            "ledger.json".to_string(),
            "record.json".to_string(),
        ] {
            let mode = std::fs::metadata(copy.join(&rel))
                .expect("meta")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "{rel} is owner-only");
        }
    }
}

/// `read_record` is `None` for a run with no snapshot, and the record once
/// commit wrote it.
async fn read_record_absent_is_none(c: &Ctx) {
    let run = RunId::parse(RUN).expect("run");
    assert!(c.host.read_record(&run).await.expect("read").is_none());
    let batch = c.batch(RUN, &[(FILE_A, b"x")], &[], None);
    c.apply(&batch).await;
    let record = c
        .host
        .read_record(&run)
        .await
        .expect("read")
        .expect("record");
    assert_eq!(record.run_id, RUN);
    assert_eq!(record.state, RecordState::Applying);
    let other = RunId::parse("20261016T100000Z-bbbbbb").expect("run");
    assert!(c.host.read_record(&other).await.expect("read").is_none());
}

/// `probe` writes nothing into the collection, and an unwritable ign-deploy
/// root is reported.
async fn probe_reports_writable_without_touching_the_collection(c: &Ctx) {
    c.seed(FILE_A, b"live");
    let before = (c.listing(), tree_names(&c.collection()));
    let report = c.host.probe().await.expect("probe");
    assert!(report.writable, "{report:?}");
    assert!(report.problems.is_empty(), "{report:?}");
    assert_eq!((c.listing(), tree_names(&c.collection())), before);
    let leftovers: Vec<String> = tree_names(&c.deploy_dir());
    assert!(
        leftovers.is_empty(),
        "the probe file is removed: {leftovers:?}"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Root ignores directory modes, so the unwritable case needs a user.
        if !rustix_is_root() {
            let dir = c.deploy_dir();
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).expect("chmod");
            let report = c.host.probe().await.expect("probe");
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
                .expect("chmod back");
            assert!(!report.writable, "{report:?}");
            assert!(!report.problems.is_empty());
            assert_eq!((c.listing(), tree_names(&c.collection())), before);
        }
    }
}

#[cfg(unix)]
fn rustix_is_root() -> bool {
    std::process::Command::new("id")
        .arg("-u")
        .output()
        .map(|o| o.stdout == b"0\n")
        .unwrap_or(false)
}

// ---- commit and restore rule rows ----------------------------------------------

const RUN2: &str = "20261016T100000Z-bbbbbb";

/// A file that exists is replaced by moving the staged copy over it: the new
/// bytes are live, the pre-image is in the snapshot, the collection holds no
/// temp or backup entry, and restore puts the old bytes back.
async fn replace_file(c: &Ctx) {
    c.seed(FILE_A, b"old");
    let before = (c.listing(), tree_names(&c.collection()));
    let batch = c.batch(RUN, &[(FILE_A, b"new")], &[], None);
    let report = c.apply(&batch).await;
    assert_eq!(report.phase, JournalPhase::Written, "{report:?}");
    assert_eq!(report.moved, vec![0]);
    assert!(report.failure.is_none() && !report.stale, "{report:?}");
    assert_eq!(c.listing().get(FILE_A), Some(&sha256_hex(b"new")));
    assert_eq!(
        tree_names(&c.collection()),
        before.1,
        "no temp, backup or dot-named entry appears in the collection"
    );
    assert_eq!(
        std::fs::read(c.snapshot_dir(RUN).join("files").join(FILE_A)).expect("pre-image"),
        b"old"
    );
    let record = c.record(RUN).expect("record");
    let entry = record
        .touched
        .iter()
        .find(|e| e.path == FILE_A)
        .expect("entry");
    assert_eq!(entry.pre_sha256, Some(sha256_hex(b"old")));
    assert_eq!(entry.post_sha256, Some(sha256_hex(b"new")));

    let restored = c.host.restore(&record).await.expect("restore");
    assert!(restored.failure.is_none(), "{restored:?}");
    assert_eq!((c.listing(), tree_names(&c.collection())), before);
}

/// A delete removes the file and each directory it emptied, deepest first,
/// but never `<module>/<type>`; restore recreates both.
async fn delete_file_and_emptied_dirs(c: &Ctx) {
    const DEEP: &str = "ignition/tag-provider/default/sub/deep.json";
    const OTHER: &str = "ignition/tag-provider/other/keep.json";
    const SIBLING: &str = "ignition/perspective/kept/stay.json";
    c.seed(DEEP, b"deep");
    c.seed(OTHER, b"other");
    c.seed(SIBLING, b"sibling");
    let before = (c.listing(), tree_names(&c.collection()));
    let batch = c.batch(RUN, &[], &[DEEP, OTHER], None);
    let report = c.apply(&batch).await;
    assert_eq!(report.phase, JournalPhase::Written, "{report:?}");
    assert_eq!(report.deleted, vec![0, 1]);
    assert_eq!(
        report.removed_dirs,
        vec![
            "ignition/tag-provider/default".to_string(),
            "ignition/tag-provider/default/sub".to_string(),
            "ignition/tag-provider/other".to_string(),
        ]
    );
    let names = tree_names(&c.collection());
    assert!(
        names.contains(&"ignition/tag-provider".to_string()),
        "the <module>/<type> directory stays: {names:?}"
    );
    assert!(
        names.contains(&SIBLING.to_string()),
        "an untouched sibling stays: {names:?}"
    );
    assert!(
        !names
            .iter()
            .any(|n| n.contains("default") || n.contains("other"))
    );

    let record = c.record(RUN).expect("record");
    let restored = c.host.restore(&record).await.expect("restore");
    assert!(restored.failure.is_none(), "{restored:?}");
    assert_eq!((c.listing(), tree_names(&c.collection())), before);
}

/// debug deploy-tag-redundancy-sync (T6): an empty `ignition/tag-definition`
/// or `ignition/tag-type-definition` folder in a mode collection alone keeps
/// a redundant pair from syncing, so a delete that empties one removes it,
/// with the folders below it. `ignition/` stays, a type folder that still
/// holds another provider stays, and `tag-group` (which a pair syncs) keeps
/// the `<module>/<type>` floor. Restore recreates every directory.
async fn delete_emptying_a_pair_tag_type_removes_its_type_folder(c: &Ctx) {
    const TAGS: &str = "ignition/tag-definition/default/Deploy/tags.json";
    const MARKER: &str = "ignition/tag-definition/default/Deploy/unary-resource.json";
    const UDTS: &str = "ignition/tag-type-definition/default/A/udts.json";
    const OTHER_UDTS: &str = "ignition/tag-type-definition/other/udts.json";
    const GROUP: &str = "ignition/tag-group/default/Fast/config.json";
    c.seed(TAGS, b"[]");
    c.seed(MARKER, b"{}");
    c.seed(UDTS, b"[]");
    c.seed(OTHER_UDTS, b"[]");
    c.seed(GROUP, b"{}");
    let before = (c.listing(), tree_names(&c.collection()));
    let batch = c.batch(RUN, &[], &[GROUP, MARKER, TAGS, UDTS], None);
    let report = c.apply(&batch).await;
    assert_eq!(report.phase, JournalPhase::Written, "{report:?}");
    assert!(report.failure.is_none(), "{report:?}");
    assert_eq!(report.deleted, vec![0, 1, 2, 3]);
    assert_eq!(
        report.removed_dirs,
        vec![
            "ignition/tag-definition".to_string(),
            "ignition/tag-definition/default".to_string(),
            "ignition/tag-definition/default/Deploy".to_string(),
            "ignition/tag-group/default".to_string(),
            "ignition/tag-group/default/Fast".to_string(),
            "ignition/tag-type-definition/default".to_string(),
            "ignition/tag-type-definition/default/A".to_string(),
        ]
    );
    let names = tree_names(&c.collection());
    assert_eq!(
        names,
        vec![
            "ignition".to_string(),
            "ignition/tag-group".to_string(),
            "ignition/tag-type-definition".to_string(),
            "ignition/tag-type-definition/other".to_string(),
            OTHER_UDTS.to_string(),
        ],
        "only the emptied tag-definition type folder goes"
    );

    let record = c.record(RUN).expect("record");
    let restored = c.host.restore(&record).await.expect("restore");
    assert!(restored.failure.is_none(), "{restored:?}");
    assert_eq!((c.listing(), tree_names(&c.collection())), before);
}

/// A restore that removes a tag unit the run created also removes the
/// `ignition/tag-definition` folder the run created for it (the rollback of
/// a tag apply, T1b): only `ignition/` is left.
async fn restore_removes_a_created_pair_tag_type_folder(c: &Ctx) {
    const TAGS: &str = "ignition/tag-definition/default/Deploy/tags.json";
    const MARKER: &str = "ignition/tag-definition/default/Deploy/unary-resource.json";
    assert!(
        tree_names(&c.collection()).is_empty(),
        "an empty collection"
    );
    let ledger = ledger_bytes(RUN, &[TAGS, MARKER]);
    let batch = c.batch(RUN, &[(TAGS, b"[]"), (MARKER, b"{}")], &[], Some(&ledger));
    let report = c.apply(&batch).await;
    assert_eq!(report.phase, JournalPhase::Written, "{report:?}");
    assert!(
        tree_names(&c.collection()).contains(&"ignition/tag-definition".to_string()),
        "the commit made the type folder"
    );
    let record = c.record(RUN).expect("record");
    let restored = c.host.restore(&record).await.expect("restore");
    assert!(restored.failure.is_none(), "{restored:?}");
    assert_eq!(
        restored.removed_dirs,
        vec![
            "ignition/tag-definition".to_string(),
            "ignition/tag-definition/default".to_string(),
            "ignition/tag-definition/default/Deploy".to_string(),
        ]
    );
    assert_eq!(c.listing(), BTreeMap::new());
    assert_eq!(tree_names(&c.collection()), vec!["ignition".to_string()]);
}

/// A prior ledger is snapshotted, replaced by the new one, and put back by
/// restore.
async fn ledger_swap_and_restore(c: &Ctx) {
    let prior = ledger_bytes("20261015T100000Z-cccccc", &[FILE_A]);
    std::fs::create_dir_all(c.deploy_dir()).expect("deploy dir");
    std::fs::write(c.deploy_dir().join("ledger.json"), &prior).expect("ledger");
    c.seed(FILE_A, b"old");
    let before = c.listing();
    let next = ledger_bytes(RUN, &[FILE_A, FILE_B]);
    let batch = c.batch(RUN, &[(FILE_A, b"new"), (FILE_B, b"b")], &[], Some(&next));
    let report = c.apply(&batch).await;
    assert_eq!(report.phase, JournalPhase::Written, "{report:?}");
    assert_eq!(c.ledger_bytes().as_deref(), Some(next.as_slice()));
    assert_eq!(
        std::fs::read(c.snapshot_dir(RUN).join("ledger.json")).expect("snapshot ledger"),
        prior,
        "the prior ledger is snapshotted"
    );

    let record = c.record(RUN).expect("record");
    let restored = c.host.restore(&record).await.expect("restore");
    assert!(restored.failure.is_none(), "{restored:?}");
    assert_eq!(c.ledger_bytes().as_deref(), Some(prior.as_slice()));
    assert_eq!(c.listing(), before);
}

/// A live file that is not what the plan was made against aborts the commit
/// before the first move: the report is `stale`, the journal and the partial
/// snapshot are gone and the collection and ledger are untouched.
async fn pre_image_mismatch_aborts_before_any_move(c: &Ctx) {
    // A changed file.
    c.seed(FILE_A, b"old");
    let ledger = ledger_bytes(RUN, &[FILE_A, FILE_B]);
    let batch = c.batch(RUN, &[(FILE_A, b"new"), (FILE_B, b"b")], &[], Some(&ledger));
    let prepared = c
        .host
        .prepare(&batch.spec, &batch.tree)
        .await
        .expect("prepare");
    c.seed(FILE_A, b"changed behind the plan");
    let before = (c.listing(), tree_names(&c.collection()));

    let report = c.host.commit(&prepared).await.expect("commit");
    assert!(report.stale, "{report:?}");
    assert!(
        report.moved.is_empty() && report.deleted.is_empty(),
        "{report:?}"
    );
    assert!(report.failure.is_some(), "{report:?}");
    assert!(c.journal().is_none(), "the journal is removed");
    assert!(
        !c.snapshot_dir(RUN).exists(),
        "the partial snapshot is removed"
    );
    assert_eq!((c.listing(), tree_names(&c.collection())), before);
    assert_eq!(c.ledger_bytes(), None, "the ledger is untouched");

    // A changed ledger.
    let batch = c.batch(RUN, &[(FILE_A, b"new")], &[], Some(&ledger));
    let prepared = c
        .host
        .prepare(&batch.spec, &batch.tree)
        .await
        .expect("prepare");
    let other = ledger_bytes("20261015T100000Z-dddddd", &[FILE_B]);
    std::fs::create_dir_all(c.deploy_dir()).expect("deploy dir");
    std::fs::write(c.deploy_dir().join("ledger.json"), &other).expect("ledger");
    let report = c.host.commit(&prepared).await.expect("commit");
    assert!(report.stale, "{report:?}");
    assert!(c.journal().is_none() && !c.snapshot_dir(RUN).exists());
    assert_eq!((c.listing(), tree_names(&c.collection())), before);
    assert_eq!(c.ledger_bytes().as_deref(), Some(other.as_slice()));
}

/// A journal that already exists makes `commit` refuse before any write, so
/// two runs against one mode collection cannot both proceed (DAPL-09).
async fn journal_present_refuses(c: &Ctx) {
    let first = c.batch(RUN, &[(FILE_A, b"a")], &[], None);
    let report = c.apply(&first).await;
    assert_eq!(report.phase, JournalPhase::Written, "{report:?}");

    let second = c.batch(RUN2, &[(FILE_B, b"b")], &[], None);
    let prepared = c
        .host
        .prepare(&second.spec, &second.tree)
        .await
        .expect("prepare");
    let before = (c.listing(), tree_names(&c.collection()));
    let journal_before =
        std::fs::read(c.deploy_dir().join("journal.json")).expect("first run's journal");

    let err = c
        .host
        .commit(&prepared)
        .await
        .expect_err("a second run is refused");
    assert_eq!(err.code(), "deploy_journal_present", "{err}");
    assert_eq!((c.listing(), tree_names(&c.collection())), before);
    assert_eq!(
        std::fs::read(c.deploy_dir().join("journal.json")).expect("journal"),
        journal_before,
        "the first run's journal is not touched"
    );
    assert!(
        !c.snapshot_dir(RUN2).exists(),
        "nothing was snapshotted for the refused run"
    );
}

/// A staged copy that is the very file it would replace is never moved onto
/// itself (C7a-4: a self-rename deletes the file). Detecting it needs the
/// inode, which the unix host has; the row is a no-op elsewhere.
async fn self_move_refused(c: &Ctx) {
    #[cfg(unix)]
    {
        c.seed(FILE_A, b"same bytes");
        let batch = c.batch(RUN, &[(FILE_A, b"same bytes")], &[], None);
        let prepared = c
            .host
            .prepare(&batch.spec, &batch.tree)
            .await
            .expect("prepare");
        // The staged copy becomes a second name for the live file.
        let staged = c.staging_dir(RUN).join("files").join(FILE_A);
        std::fs::remove_file(&staged).expect("remove staged copy");
        std::fs::hard_link(c.collection().join(FILE_A), &staged).expect("hard link");

        let report = c.host.commit(&prepared).await.expect("commit");
        assert_eq!(report.phase, JournalPhase::Writing, "{report:?}");
        assert!(report.moved.is_empty(), "{report:?}");
        let failure = report.failure.expect("a failure");
        assert!(failure.contains("write 0"), "{failure}");
        assert_eq!(
            std::fs::read(c.collection().join(FILE_A)).expect("the file survives"),
            b"same bytes"
        );
    }
    #[cfg(not(unix))]
    let _ = c;
}

/// A path the gateway owns, a dot-named component or a path with fewer than
/// three components is refused before any I/O by `prepare` and `restore`
/// (research Pitfall 21).
async fn gateway_owned_file_refused(c: &Ctx) {
    c.seed(FILE_A, b"live");
    let before = (c.listing(), tree_names(&c.collection()));
    for bad in [
        "ignition/tag-provider/config-mode.json",
        "ignition/tag-provider/.hidden/x.json",
        "ignition/tag-provider",
    ] {
        let batch = c.batch(RUN, &[(bad, b"x")], &[], None);
        let err = c
            .host
            .prepare(&batch.spec, &batch.tree)
            .await
            .expect_err("prepare refuses the path");
        assert_eq!(err.code(), "transport_failed", "{bad}: {err}");
        assert!(
            !c.deploy_dir().exists(),
            "{bad}: nothing was written before the refusal"
        );
        assert_eq!((c.listing(), tree_names(&c.collection())), before);
    }

    // `restore` reads the paths from the record, so it refuses them too.
    let good = c.batch(RUN, &[(FILE_B, b"b")], &[], None);
    c.apply(&good).await;
    let mut record = c.record(RUN).expect("record");
    let journal_before = std::fs::read(c.deploy_dir().join("journal.json")).expect("journal");
    let after_commit = (c.listing(), tree_names(&c.collection()));
    record.touched[0].path = "ignition/tag-provider/config-mode.json".to_string();
    let err = c
        .host
        .restore(&record)
        .await
        .expect_err("restore refuses the path");
    assert_eq!(err.code(), "transport_failed", "{err}");
    assert_eq!((c.listing(), tree_names(&c.collection())), after_commit);
    assert_eq!(
        std::fs::read(c.deploy_dir().join("journal.json")).expect("journal"),
        journal_before,
        "restore wrote nothing, not even its journal"
    );
}

/// A directory where a file must go is a pre-image mismatch: the commit is
/// `stale`, nothing moves and the directory stays.
async fn directory_where_file_goes_is_stale(c: &Ctx) {
    c.seed(FILE_B, b"other");
    let batch = c.batch(RUN, &[(FILE_A, b"a"), (FILE_B, b"b")], &[], None);
    let prepared = c
        .host
        .prepare(&batch.spec, &batch.tree)
        .await
        .expect("prepare");
    // After the plan was made, a directory appears where FILE_A goes.
    c.seed(&format!("{FILE_A}/inner.json"), b"inner");
    let before = (c.listing(), tree_names(&c.collection()));

    let report = c.host.commit(&prepared).await.expect("commit");
    assert!(report.stale, "{report:?}");
    assert!(report.moved.is_empty(), "{report:?}");
    assert!(c.journal().is_none() && !c.snapshot_dir(RUN).exists());
    assert_eq!((c.listing(), tree_names(&c.collection())), before);
    assert!(c.collection().join(FILE_A).is_dir(), "the directory stays");
}

/// A directory of the target path that became a symlink after the plan was
/// made is not followed: the commit is `stale` and nothing is written through
/// the link.
async fn symlinked_target_dir_is_refused(c: &Ctx) {
    #[cfg(unix)]
    {
        let batch = c.batch(RUN, &[(FILE_A, b"a")], &[], None);
        let prepared = c
            .host
            .prepare(&batch.spec, &batch.tree)
            .await
            .expect("prepare");
        let outside = tempfile::tempdir().expect("outside");
        std::os::unix::fs::symlink(outside.path(), c.collection().join("ignition"))
            .expect("symlink");

        let report = c.host.commit(&prepared).await.expect("commit");
        assert!(report.stale, "{report:?}");
        assert!(report.moved.is_empty(), "{report:?}");
        assert!(c.journal().is_none() && !c.snapshot_dir(RUN).exists());
        assert_eq!(
            std::fs::read_dir(outside.path()).expect("outside").count(),
            0,
            "nothing was written through the link"
        );
    }
    #[cfg(not(unix))]
    let _ = c;
}

/// Running `restore` twice for one run leaves byte-identical collection
/// contents and ledger (DAPL-07 idempotency).
async fn restore_twice_is_idempotent(c: &Ctx) {
    let prior = ledger_bytes("20261015T100000Z-cccccc", &[FILE_A]);
    std::fs::create_dir_all(c.deploy_dir()).expect("deploy dir");
    std::fs::write(c.deploy_dir().join("ledger.json"), &prior).expect("ledger");
    c.seed(FILE_A, b"old a");
    c.seed(FILE_C, b"old c");
    let before = (c.listing(), tree_names(&c.collection()));
    let next = ledger_bytes(RUN, &[FILE_A, FILE_B]);
    let batch = c.batch(
        RUN,
        &[(FILE_A, b"new a"), (FILE_B, b"new b")],
        &[FILE_C],
        Some(&next),
    );
    let report = c.apply(&batch).await;
    assert_eq!(report.phase, JournalPhase::Written, "{report:?}");
    let record = c.record(RUN).expect("record");

    let first = c.host.restore(&record).await.expect("first restore");
    assert!(first.failure.is_none(), "{first:?}");
    let once = (c.listing(), tree_names(&c.collection()), c.ledger_bytes());
    assert_eq!((once.0.clone(), once.1.clone()), before);
    assert_eq!(once.2.as_deref(), Some(prior.as_slice()));

    let second = c.host.restore(&record).await.expect("second restore");
    assert!(second.failure.is_none(), "{second:?}");
    let twice = (c.listing(), tree_names(&c.collection()), c.ledger_bytes());
    assert_eq!(twice, once, "a second restore changes nothing");
    assert_eq!(c.journal().expect("journal").phase, JournalPhase::Restoring);
}

// ---- quick 261102-cef (A2): the core collection -----------------------------

const T_TAGS: &str = "ignition/tag-definition/default/Deploy/tags.json";
const T_MARK: &str = "ignition/tag-definition/default/Deploy/unary-resource.json";
const C_TAGS: &str = ".core/ignition/tag-definition/default/Deploy/tags.json";
const C_MARK: &str = ".core/ignition/tag-definition/default/Deploy/unary-resource.json";
/// A Designer folder beside ign's in `core`.
const C_SIBLING: &str = "ignition/tag-definition/default/Other/tags.json";
const TAGS_BYTES: &[u8] = br#"[{"name":"Canary","tagType":"AtomicTag"}]"#;
const MARK_BYTES: &[u8] = br#"{"files":["tags.json"]}"#;

/// The migration seed: the unit in the mode collection, `core` with a
/// Designer sibling folder.
fn seed_migration(c: &Ctx) {
    c.seed(T_TAGS, TAGS_BYTES);
    c.seed(T_MARK, MARK_BYTES);
    c.seed_core(C_SIBLING, b"[]");
}

/// The migration batch: write the unit into `core`, delete the mode copy.
fn migration_batch(c: &Ctx) -> Batch {
    let ledger = ledger_bytes(RUN, &[C_TAGS, C_MARK]);
    c.batch(
        RUN,
        &[(C_TAGS, TAGS_BYTES), (C_MARK, MARK_BYTES)],
        &[T_TAGS, T_MARK],
        Some(&ledger),
    )
}

/// D3: one batch writes the unit into `core` and deletes its mode copy; the
/// emptied mode type folder goes (floor 2), the Designer sibling in `core`
/// stays, the mode pre-images are in the `files/` slot, the fingerprint of
/// the touched keys is the post state, and the record names the `.core/`
/// keys.
async fn core_migrate_mode_unit_in_one_commit(c: &Ctx) {
    seed_migration(c);
    let sibling = c.core_listing();
    let batch = migration_batch(c);
    let report = c.apply(&batch).await;
    assert_eq!(report.phase, JournalPhase::Written, "{report:?}");
    assert!(report.failure.is_none() && !report.stale, "{report:?}");
    assert_eq!(
        (report.moved.clone(), report.deleted.clone()),
        (vec![0, 1], vec![0, 1])
    );
    let core = c.core_listing();
    assert_eq!(core.get(T_TAGS), Some(&sha256_hex(TAGS_BYTES)));
    assert_eq!(core.get(T_MARK), Some(&sha256_hex(MARK_BYTES)));
    assert_eq!(
        core.get(C_SIBLING),
        sibling.get(C_SIBLING),
        "the sibling is untouched"
    );
    assert_eq!(
        tree_names(&c.collection()),
        vec!["ignition".to_string()],
        "the mode copy and its emptied type folder are gone"
    );
    assert_eq!(
        std::fs::read(c.snapshot_dir(RUN).join("files").join(T_TAGS)).expect("pre-image"),
        TAGS_BYTES
    );
    let record = c.record(RUN).expect("record");
    let keys: Vec<String> = record.touched.iter().map(|e| e.path.clone()).collect();
    assert_eq!(keys, [C_TAGS, C_MARK, T_TAGS, T_MARK, LEDGER_KEY]);
    let live = c.host.fingerprint(&keys).await.expect("fingerprint");
    assert_eq!(live, record.post_map());
}

/// Restoring the migration puts the mode copy back byte-equal and removes
/// the created `core` files and their emptied folders down to
/// `<module>/<type>`; the sibling stays; a second restore changes nothing.
async fn core_restore_migration_puts_mode_back(c: &Ctx) {
    seed_migration(c);
    let before = (
        c.listing(),
        tree_names(&c.collection()),
        c.core_listing(),
        tree_names(&c.core_root()),
    );
    let report = c.apply(&migration_batch(c)).await;
    assert_eq!(report.phase, JournalPhase::Written, "{report:?}");
    let record = c.record(RUN).expect("record");
    let restored = c.host.restore(&record).await.expect("restore");
    assert!(restored.failure.is_none(), "{restored:?}");
    assert_eq!(
        restored.removed_dirs,
        vec![".core/ignition/tag-definition/default/Deploy".to_string()]
    );
    let after = (
        c.listing(),
        tree_names(&c.collection()),
        c.core_listing(),
        tree_names(&c.core_root()),
    );
    assert_eq!(after, before);
    assert!(c.core_root().join("ignition/tag-definition").is_dir());
    let again = c.host.restore(&record).await.expect("second restore");
    assert!(again.failure.is_none(), "{again:?}");
    assert_eq!(
        (
            c.listing(),
            tree_names(&c.collection()),
            c.core_listing(),
            tree_names(&c.core_root()),
        ),
        before
    );
}

/// A `core` file is replaced only from its pre-image: the right one moves
/// the new bytes in and snapshots the old ones in the `core/` slot; a wrong
/// one is stale before any move, and neither collection changes.
async fn core_replace_checks_pre_image(c: &Ctx) {
    c.seed_core(T_TAGS, b"old");
    // a wrong pre-image first: stale before any move
    let batch = c.batch(RUN2, &[(C_TAGS, b"newer")], &[], None);
    let prepared = c
        .host
        .prepare(&batch.spec, &batch.tree)
        .await
        .expect("prepare");
    c.seed_core(T_TAGS, b"changed behind the plan");
    let before = (c.listing(), c.core_listing(), tree_names(&c.core_root()));
    let report = c.host.commit(&prepared).await.expect("commit");
    assert!(report.stale, "{report:?}");
    assert!(report.moved.is_empty(), "{report:?}");
    assert!(c.journal().is_none(), "the journal is removed");
    assert!(
        !c.snapshot_dir(RUN2).exists(),
        "the partial snapshot is removed"
    );
    assert_eq!(
        (c.listing(), c.core_listing(), tree_names(&c.core_root())),
        before
    );

    // the right one replaces the file and snapshots the old bytes
    c.seed_core(T_TAGS, b"old");
    let batch = c.batch(RUN, &[(C_TAGS, b"new")], &[], None);
    let report = c.apply(&batch).await;
    assert_eq!(report.phase, JournalPhase::Written, "{report:?}");
    assert_eq!(c.core_listing().get(T_TAGS), Some(&sha256_hex(b"new")));
    assert_eq!(
        std::fs::read(c.snapshot_dir(RUN).join("core").join(T_TAGS)).expect("core slot"),
        b"old"
    );
    let record = c.record(RUN).expect("record");
    let restored = c.host.restore(&record).await.expect("restore");
    assert!(restored.failure.is_none(), "{restored:?}");
    assert_eq!(c.core_listing().get(T_TAGS), Some(&sha256_hex(b"old")));
}

/// Deleting a unit from `core` removes it and its emptied provider folder,
/// and keeps `core/ignition/tag-definition` (floor 3); restore recreates
/// them.
async fn core_delete_keeps_core_type_folder(c: &Ctx) {
    c.seed_core(T_TAGS, TAGS_BYTES);
    c.seed_core(T_MARK, MARK_BYTES);
    let before = (c.core_listing(), tree_names(&c.core_root()));
    let batch = c.batch(RUN, &[], &[C_TAGS, C_MARK], None);
    let report = c.apply(&batch).await;
    assert_eq!(report.phase, JournalPhase::Written, "{report:?}");
    assert!(report.failure.is_none(), "{report:?}");
    assert_eq!(report.deleted, vec![0, 1]);
    assert_eq!(
        report.removed_dirs,
        vec![
            ".core/ignition/tag-definition/default".to_string(),
            ".core/ignition/tag-definition/default/Deploy".to_string(),
        ]
    );
    assert_eq!(
        tree_names(&c.core_root()),
        vec![
            "ignition".to_string(),
            "ignition/tag-definition".to_string()
        ],
        "core/ignition/tag-definition stays"
    );
    let record = c.record(RUN).expect("record");
    let restored = c.host.restore(&record).await.expect("restore");
    assert!(restored.failure.is_none(), "{restored:?}");
    assert_eq!((c.core_listing(), tree_names(&c.core_root())), before);
}

/// Without `config/resources/core` a batch with a `.core/` key is refused
/// and `core` is never created; the mode collection is unchanged. A
/// symlinked `core` is refused the same way.
async fn core_root_absent_never_created(c: &Ctx) {
    c.seed(FILE_A, b"live");
    let before = (c.listing(), tree_names(&c.collection()));
    let batch = c.batch(RUN, &[(C_TAGS, TAGS_BYTES), (FILE_B, b"b")], &[], None);
    let err = match c.host.prepare(&batch.spec, &batch.tree).await {
        Err(err) => err,
        Ok(prepared) => c
            .host
            .commit(&prepared)
            .await
            .expect_err("the commit refuses without core"),
    };
    assert_eq!(err.code(), "transport_failed", "{err}");
    assert!(!c.core_root().exists(), "core is never created");
    assert_eq!((c.listing(), tree_names(&c.collection())), before);
    assert!(c.journal().is_none(), "no journal");

    #[cfg(unix)]
    {
        let outside = tempfile::tempdir().expect("outside");
        std::os::unix::fs::symlink(outside.path(), c.core_root()).expect("symlink");
        let batch = c.batch(RUN2, &[(C_TAGS, TAGS_BYTES)], &[], None);
        let refused = match c.host.prepare(&batch.spec, &batch.tree).await {
            Err(err) => err,
            Ok(prepared) => c
                .host
                .commit(&prepared)
                .await
                .expect_err("the commit refuses a symlinked core"),
        };
        assert_eq!(refused.code(), "transport_failed", "{refused}");
        assert_eq!(
            std::fs::read_dir(outside.path()).expect("outside").count(),
            0,
            "nothing was written through the link"
        );
        assert_eq!((c.listing(), tree_names(&c.collection())), before);
    }
}

/// A `.core/` key outside the two routed tag types is refused by `prepare`
/// before anything is written, and by `restore` when a record names one.
async fn core_key_outside_tag_types_refused(c: &Ctx) {
    std::fs::create_dir_all(c.core_root()).expect("core");
    c.seed(FILE_A, b"live");
    let before = (
        c.listing(),
        tree_names(&c.collection()),
        tree_names(&c.core_root()),
    );
    for bad in [
        ".core/ignition/tag-provider/p/config.json",
        ".core/ignition/database-translator/X/config.json",
    ] {
        let batch = c.batch(RUN, &[(bad, b"x")], &[], None);
        let err = c
            .host
            .prepare(&batch.spec, &batch.tree)
            .await
            .expect_err("prepare refuses the key");
        assert_eq!(err.code(), "transport_failed", "{bad}: {err}");
        assert!(
            !c.deploy_dir().exists(),
            "{bad}: nothing was written before the refusal"
        );
        assert_eq!(
            (
                c.listing(),
                tree_names(&c.collection()),
                tree_names(&c.core_root())
            ),
            before
        );
    }

    let good = c.batch(RUN, &[(C_TAGS, TAGS_BYTES)], &[], None);
    c.apply(&good).await;
    let mut record = c.record(RUN).expect("record");
    let journal_before = std::fs::read(c.deploy_dir().join("journal.json")).expect("journal");
    let after_commit = (c.listing(), c.core_listing());
    record.touched[0].path = ".core/ignition/tag-provider/p/config.json".to_string();
    let err = c
        .host
        .restore(&record)
        .await
        .expect_err("restore refuses the key");
    assert_eq!(err.code(), "transport_failed", "{err}");
    assert_eq!((c.listing(), c.core_listing()), after_commit);
    assert_eq!(
        std::fs::read(c.deploy_dir().join("journal.json")).expect("journal"),
        journal_before,
        "restore wrote nothing, not even its journal"
    );
}

/// P10 (O4): a run that touches a `.core/` key needs `core` and its tag
/// folders writable. A missing `core` is a problem naming it; present, it
/// passes; a run without a core key ignores a missing `core`; an unwritable
/// core tag type folder is a problem naming that folder.
async fn core_probe_checks_core_root(c: &Ctx) {
    let touched = [C_TAGS.to_string(), LEDGER_KEY.to_string()];
    let report = c.host.probe_paths(&touched).await.expect("probe");
    assert!(!report.writable, "{report:?}");
    assert!(
        report
            .problems
            .iter()
            .any(|p| p.contains("config/resources/core")),
        "{report:?}"
    );
    let report = c
        .host
        .probe_paths(&[FILE_A.to_string(), LEDGER_KEY.to_string()])
        .await
        .expect("probe");
    assert!(report.writable, "no core key, no core check: {report:?}");

    std::fs::create_dir_all(c.core_root()).expect("core");
    let report = c.host.probe_paths(&touched).await.expect("probe");
    assert!(report.writable, "{report:?}");
    assert!(
        !c.core_root().join("ignition").exists(),
        "the probe creates nothing"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if !rustix_is_root() {
            let folder = c.core_root().join("ignition/tag-definition");
            std::fs::create_dir_all(&folder).expect("type folder");
            std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o555))
                .expect("chmod");
            let report = c.host.probe_paths(&touched).await.expect("probe");
            std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755))
                .expect("chmod back");
            assert!(!report.writable, "{report:?}");
            assert!(
                report
                    .problems
                    .iter()
                    .any(|p| p.contains("config/resources/core/ignition/tag-definition")),
                "{report:?}"
            );
        }
    }
}

/// F4 (quick 261103-ell): a restore whose `.core/` records are all files the
/// run created needs no `config/resources/core`: those records are removed
/// (a no-op), the mode pre-images are put back, and no host creates `core`.
/// A `.core/` record with a pre-image still fails, naming the core
/// collection, and nothing changes.
async fn core_restore_created_only_without_core_root(c: &Ctx) {
    // (a) the migration: created `.core/` files, deleted mode files
    seed_migration(c);
    let mode_before = (c.listing(), tree_names(&c.collection()));
    let report = c.apply(&migration_batch(c)).await;
    assert_eq!(report.phase, JournalPhase::Written, "{report:?}");
    let record = c.record(RUN).expect("record");
    std::fs::remove_dir_all(c.core_root()).expect("remove core");
    let restored = c.host.restore(&record).await.expect("restore");
    assert!(restored.failure.is_none(), "{restored:?}");
    let core_indices: Vec<usize> = record
        .touched
        .iter()
        .enumerate()
        .filter(|(_, e)| e.path.starts_with(".core/"))
        .map(|(i, _)| i)
        .collect();
    assert_eq!(core_indices, [0, 1]);
    for i in &core_indices {
        assert!(restored.deleted.contains(i), "{restored:?}");
    }
    assert_eq!(
        (c.listing(), tree_names(&c.collection())),
        mode_before,
        "the mode copy is back"
    );
    assert!(!c.core_root().exists(), "core is never created");
    let again = c.host.restore(&record).await.expect("second restore");
    assert!(again.failure.is_none(), "{again:?}");
    assert_eq!(
        (c.listing(), tree_names(&c.collection())),
        mode_before,
        "a second restore changes nothing"
    );
    assert!(!c.core_root().exists(), "core is never created");

    // (b) a `.core/` record with a pre-image needs core (the first run's
    // restoring journal goes, as an operator's finalize would remove it)
    std::fs::remove_file(c.deploy_dir().join("journal.json")).expect("journal");
    c.seed_core(T_TAGS, b"old");
    let batch = c.batch(RUN2, &[(C_TAGS, b"new")], &[], None);
    let report = c.apply(&batch).await;
    assert_eq!(report.phase, JournalPhase::Written, "{report:?}");
    let record = c.record(RUN2).expect("record");
    std::fs::remove_dir_all(c.core_root()).expect("remove core");
    let before = (c.listing(), tree_names(&c.collection()));
    let restored = c.host.restore(&record).await.expect("restore");
    let failure = restored.failure.expect("a pre-image needs core");
    assert!(failure.contains("core"), "{failure}");
    assert!(!c.core_root().exists(), "core is never created");
    assert_eq!((c.listing(), tree_names(&c.collection())), before);
}

/// F5 (quick 261103-ell): the probe of a run touching a `.core/` key refuses a
/// `core/ignition/<type>` or `core/ignition` that is a symlink, not a
/// directory or (unix) a directory the account cannot open or search. It
/// names the folder, never probes the folder above it, and creates nothing.
async fn core_probe_refuses_unsafe_type_folder(c: &Ctx) {
    let touched = [C_TAGS.to_string(), LEDGER_KEY.to_string()];
    let reset = |c: &Ctx| {
        let _ = std::fs::remove_dir_all(c.core_root());
        std::fs::create_dir_all(c.core_root().join("ignition")).expect("core/ignition");
    };
    let refused = |c: &Ctx, what: &str, report: ignition_core::deploy::apply::host::ProbeReport| {
        assert!(!report.writable, "{what}: {report:?}");
        assert!(
            report
                .problems
                .iter()
                .any(|p| p.contains("config/resources/core/ignition")),
            "{what}: {report:?}"
        );
        assert!(
            !c.core_root().join("ignition/tag-type-definition").exists(),
            "{what}: the probe creates nothing"
        );
    };

    // (a) a regular file where the type folder goes
    reset(c);
    std::fs::write(c.core_root().join("ignition/tag-definition"), b"x").expect("file");
    let names = tree_names(&c.core_root());
    let report = c.host.probe_paths(&touched).await.expect("probe");
    refused(c, "a file at the type folder", report);
    assert_eq!(tree_names(&c.core_root()), names);

    // (b) a regular file where core/ignition goes, no type folder
    let _ = std::fs::remove_dir_all(c.core_root());
    std::fs::create_dir_all(c.core_root()).expect("core");
    std::fs::write(c.core_root().join("ignition"), b"x").expect("file");
    let names = tree_names(&c.core_root());
    let report = c.host.probe_paths(&touched).await.expect("probe");
    refused(c, "a file at core/ignition", report);
    assert_eq!(tree_names(&c.core_root()), names);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // (c) the type folder is a symlink to a writable directory elsewhere
        reset(c);
        let outside = tempfile::tempdir().expect("outside");
        std::os::unix::fs::symlink(
            outside.path(),
            c.core_root().join("ignition/tag-definition"),
        )
        .expect("symlink");
        let report = c.host.probe_paths(&touched).await.expect("probe");
        refused(c, "a symlinked type folder", report);
        assert_eq!(
            std::fs::read_dir(outside.path()).expect("outside").count(),
            0,
            "nothing was written through the link"
        );

        // (d) a real directory the account cannot open or search
        if !rustix_is_root() {
            for mode in [0o000, 0o200] {
                reset(c);
                let folder = c.core_root().join("ignition/tag-definition");
                std::fs::create_dir(&folder).expect("type folder");
                std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode))
                    .expect("chmod");
                let report = c.host.probe_paths(&touched).await.expect("probe");
                std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755))
                    .expect("chmod back");
                refused(c, &format!("a type folder of mode {mode:o}"), report);
            }
        }
    }
}

/// C5-C8 (quick 261104-7cy): the probe of a run touching a `.core/` key walks
/// each touched key's folders top-down from `core/ignition` to the key's
/// parent. A symlink, junction or non-directory at any level (`core/ignition`
/// included) is refused, and so is an existing folder at or below the type
/// folder that is not writable and searchable. A whole writable path, or a
/// writable type folder with the levels below it missing, passes. Nothing is
/// created or written through a link.
async fn core_probe_walks_every_folder_on_a_touched_path(c: &Ctx) {
    let touched = [C_TAGS.to_string(), LEDGER_KEY.to_string()];
    let reset = |c: &Ctx| {
        let _ = std::fs::remove_dir_all(c.core_root());
        std::fs::create_dir_all(c.core_root()).expect("core");
    };
    let refused = |what: &str, report: &ignition_core::deploy::apply::host::ProbeReport| {
        assert!(!report.writable, "{what}: {report:?}");
        assert!(
            report
                .problems
                .iter()
                .any(|p| p.contains("config/resources/core/ignition/tag-definition")),
            "{what}: {report:?}"
        );
    };
    let deploy = c.core_root().join("ignition/tag-definition/default/Deploy");

    // (b) a regular file where a folder below the type folder goes
    reset(c);
    std::fs::create_dir_all(c.core_root().join("ignition/tag-definition")).expect("type folder");
    std::fs::write(c.core_root().join("ignition/tag-definition/default"), b"x").expect("file");
    let names = tree_names(&c.core_root());
    let report = c.host.probe_paths(&touched).await.expect("probe");
    refused("a file below the type folder", &report);
    assert_eq!(
        tree_names(&c.core_root()),
        names,
        "the probe creates nothing"
    );

    // (f) the whole path exists and is writable
    reset(c);
    std::fs::create_dir_all(&deploy).expect("whole path");
    let report = c.host.probe_paths(&touched).await.expect("probe");
    assert!(report.writable, "a writable path: {report:?}");

    // (g) the type folder exists and is writable, `default` is missing
    reset(c);
    std::fs::create_dir_all(c.core_root().join("ignition/tag-definition")).expect("type folder");
    let names = tree_names(&c.core_root());
    let report = c.host.probe_paths(&touched).await.expect("probe");
    assert!(report.writable, "a writable type folder: {report:?}");
    assert_eq!(
        tree_names(&c.core_root()),
        names,
        "the probe creates nothing"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // (a) an existing folder below the type folder is not writable
        if !rustix_is_root() {
            reset(c);
            std::fs::create_dir_all(&deploy).expect("whole path");
            std::fs::set_permissions(&deploy, std::fs::Permissions::from_mode(0o555))
                .expect("chmod");
            let names = tree_names(&c.core_root());
            let report = c.host.probe_paths(&touched).await.expect("probe");
            std::fs::set_permissions(&deploy, std::fs::Permissions::from_mode(0o755))
                .expect("chmod back");
            refused("an unwritable folder below the type folder", &report);
            assert_eq!(
                tree_names(&c.core_root()),
                names,
                "the probe creates nothing"
            );
        }

        // (c) a folder below the type folder is a symlink to a writable
        // directory outside core
        reset(c);
        std::fs::create_dir_all(c.core_root().join("ignition/tag-definition"))
            .expect("type folder");
        let outside = tempfile::tempdir().expect("outside");
        std::os::unix::fs::symlink(
            outside.path(),
            c.core_root().join("ignition/tag-definition/default"),
        )
        .expect("symlink");
        let names = tree_names(&c.core_root());
        let report = c.host.probe_paths(&touched).await.expect("probe");
        refused("a symlinked folder below the type folder", &report);
        assert_eq!(
            tree_names(&c.core_root()),
            names,
            "the probe creates nothing"
        );
        assert_eq!(
            std::fs::read_dir(outside.path()).expect("outside").count(),
            0,
            "nothing was written through the link"
        );

        // (d) core/ignition is a symlink to a directory holding a writable
        // tag-definition
        reset(c);
        let outside = tempfile::tempdir().expect("outside");
        std::fs::create_dir(outside.path().join("tag-definition")).expect("outside type folder");
        std::os::unix::fs::symlink(outside.path(), c.core_root().join("ignition"))
            .expect("symlink");
        let names = tree_names(&c.core_root());
        let report = c.host.probe_paths(&touched).await.expect("probe");
        refused("a symlinked core/ignition", &report);
        assert_eq!(
            tree_names(&c.core_root()),
            names,
            "the probe creates nothing"
        );
        assert_eq!(
            tree_names(outside.path()),
            ["tag-definition"],
            "nothing was written through the link"
        );
    }

    #[cfg(windows)]
    {
        // (e) core\ignition is a junction to a directory holding tag-definition
        reset(c);
        let outside = tempfile::tempdir().expect("outside");
        std::fs::create_dir(outside.path().join("tag-definition")).expect("outside type folder");
        let link = c.core_root().join("ignition");
        make_junction(&link, outside.path());
        let report = c.host.probe_paths(&touched).await.expect("probe");
        std::fs::remove_dir(&link).expect("remove the junction");
        refused("a junctioned core\\ignition", &report);
        assert_eq!(
            tree_names(outside.path()),
            ["tag-definition"],
            "nothing was written through the junction"
        );
    }
    reset(c);
}

// ---- the local host --------------------------------------------------------

async fn run_local(name: &str) {
    let scenario = scenarios()
        .into_iter()
        .find(|s| s.name == name)
        .unwrap_or_else(|| panic!("no row named {name}"));
    let ctx = Ctx::local();
    (scenario.run)(&ctx).await;
}

#[tokio::test]
async fn conformance_local_add_one_file() {
    run_local("add_one_file").await;
}

#[tokio::test]
async fn conformance_local_fingerprint_is_read_only() {
    run_local("fingerprint_is_read_only").await;
}

#[tokio::test]
async fn conformance_local_finalize_removes_journal_and_staging_keeps_snapshot() {
    run_local("finalize_removes_journal_and_staging_keeps_snapshot").await;
}

#[tokio::test]
async fn conformance_local_discard_interrupted_touches_no_collection_file() {
    run_local("discard_interrupted_touches_no_collection_file").await;
}

#[tokio::test]
async fn conformance_local_fetch_snapshot_copies_with_hashes() {
    run_local("fetch_snapshot_copies_with_hashes").await;
}

#[tokio::test]
async fn conformance_local_read_record_absent_is_none() {
    run_local("read_record_absent_is_none").await;
}

#[tokio::test]
async fn conformance_local_probe_reports_writable_without_touching_the_collection() {
    run_local("probe_reports_writable_without_touching_the_collection").await;
}

#[tokio::test]
async fn conformance_local_replace_file() {
    run_local("replace_file").await;
}

#[tokio::test]
async fn conformance_local_delete_file_and_emptied_dirs() {
    run_local("delete_file_and_emptied_dirs").await;
}

#[tokio::test]
async fn conformance_local_delete_emptying_a_pair_tag_type_removes_its_type_folder() {
    run_local("delete_emptying_a_pair_tag_type_removes_its_type_folder").await;
}

#[tokio::test]
async fn conformance_local_restore_removes_a_created_pair_tag_type_folder() {
    run_local("restore_removes_a_created_pair_tag_type_folder").await;
}

#[tokio::test]
async fn conformance_local_ledger_swap_and_restore() {
    run_local("ledger_swap_and_restore").await;
}

#[tokio::test]
async fn conformance_local_pre_image_mismatch_aborts_before_any_move() {
    run_local("pre_image_mismatch_aborts_before_any_move").await;
}

#[tokio::test]
async fn conformance_local_journal_present_refuses() {
    run_local("journal_present_refuses").await;
}

#[tokio::test]
async fn conformance_local_self_move_refused() {
    run_local("self_move_refused").await;
}

#[tokio::test]
async fn conformance_local_gateway_owned_file_refused() {
    run_local("gateway_owned_file_refused").await;
}

#[tokio::test]
async fn conformance_local_directory_where_file_goes_is_stale() {
    run_local("directory_where_file_goes_is_stale").await;
}

#[tokio::test]
async fn conformance_local_symlinked_target_dir_is_refused() {
    run_local("symlinked_target_dir_is_refused").await;
}

#[tokio::test]
async fn conformance_local_restore_twice_is_idempotent() {
    run_local("restore_twice_is_idempotent").await;
}

#[tokio::test]
async fn conformance_local_core_migrate_mode_unit_in_one_commit() {
    run_local("core_migrate_mode_unit_in_one_commit").await;
}

#[tokio::test]
async fn conformance_local_core_restore_migration_puts_mode_back() {
    run_local("core_restore_migration_puts_mode_back").await;
}

#[tokio::test]
async fn conformance_local_core_replace_checks_pre_image() {
    run_local("core_replace_checks_pre_image").await;
}

#[tokio::test]
async fn conformance_local_core_delete_keeps_core_type_folder() {
    run_local("core_delete_keeps_core_type_folder").await;
}

#[tokio::test]
async fn conformance_local_core_root_absent_never_created() {
    run_local("core_root_absent_never_created").await;
}

#[tokio::test]
async fn conformance_local_core_key_outside_tag_types_refused() {
    run_local("core_key_outside_tag_types_refused").await;
}

#[tokio::test]
async fn conformance_local_core_probe_checks_core_root() {
    run_local("core_probe_checks_core_root").await;
}

#[tokio::test]
async fn conformance_local_core_restore_created_only_without_core_root() {
    run_local("core_restore_created_only_without_core_root").await;
}

#[tokio::test]
async fn conformance_local_core_probe_refuses_unsafe_type_folder() {
    run_local("core_probe_refuses_unsafe_type_folder").await;
}

#[tokio::test]
async fn conformance_local_core_probe_walks_every_folder_on_a_touched_path() {
    run_local("core_probe_walks_every_folder_on_a_touched_path").await;
}

// ---- the POSIX script host ---------------------------------------------------

#[cfg(unix)]
async fn run_sh(name: &str) {
    let scenario = scenarios()
        .into_iter()
        .find(|s| s.name == name)
        .unwrap_or_else(|| panic!("no row named {name}"));
    let ctx = Ctx::sh();
    (scenario.run)(&ctx).await;
}

#[cfg(unix)]
#[tokio::test]
async fn conformance_sh_add_one_file() {
    run_sh("add_one_file").await;
}

/// One byte of the staged script is changed after upload: the stub exits
/// before running anything, the call is `transport_failed` and the collection,
/// the journal and the snapshots are untouched (T-23-25).
#[cfg(unix)]
#[tokio::test]
async fn stub_refuses_a_tampered_script() {
    let c = Ctx::sh();
    c.seed(FILE_B, b"live");
    let before = (c.listing(), tree_names(c.root()));
    let batch = c.batch(RUN, &[(FILE_A, br#"{"a":1}"#)], &[], None);
    let prepared = c
        .host
        .prepare(&batch.spec, &batch.tree)
        .await
        .expect("prepare");
    let script = c.staging_dir(RUN).join("commit.sh");
    let mut bytes = std::fs::read(&script).expect("the script was uploaded");
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0x01;
    std::fs::write(&script, bytes).expect("tamper");
    let staged = tree_names(c.root());

    let err = c
        .host
        .commit(&prepared)
        .await
        .expect_err("a tampered script must not run");
    assert_eq!(err.code(), "transport_failed", "{err}");
    let text = err.to_string();
    assert!(text.contains("commit"), "names the op: {text}");
    assert!(text.contains("does not match its hash"), "{text}");
    assert_eq!(c.listing(), before.0, "the collection is untouched");
    assert!(c.journal().is_none(), "no journal was written");
    assert!(!c.snapshot_dir(RUN).exists(), "no snapshot was made");
    assert_eq!(tree_names(c.root()), staged, "nothing else changed");
}

/// One byte of `work.tsv` is changed after upload: refused the same way.
#[cfg(unix)]
#[tokio::test]
async fn stub_refuses_a_tampered_work_list() {
    let c = Ctx::sh();
    c.seed(FILE_B, b"live");
    let before = c.listing();
    let batch = c.batch(RUN, &[(FILE_A, br#"{"a":1}"#)], &[], None);
    let prepared = c
        .host
        .prepare(&batch.spec, &batch.tree)
        .await
        .expect("prepare");
    let work = c.staging_dir(RUN).join("work.tsv");
    let mut bytes = std::fs::read(&work).expect("the work list was uploaded");
    let at = bytes.iter().position(|b| *b == b'a').expect("a letter");
    bytes[at] = b'b';
    std::fs::write(&work, bytes).expect("tamper");

    let err = c
        .host
        .commit(&prepared)
        .await
        .expect_err("a tampered work list must not run");
    assert_eq!(err.code(), "transport_failed", "{err}");
    assert!(err.to_string().contains("does not match its hash"), "{err}");
    assert_eq!(c.listing(), before, "the collection is untouched");
    assert!(c.journal().is_none());
    assert!(!c.snapshot_dir(RUN).exists());
}

#[cfg(unix)]
#[tokio::test]
async fn conformance_sh_fingerprint_is_read_only() {
    run_sh("fingerprint_is_read_only").await;
}

#[cfg(unix)]
#[tokio::test]
async fn conformance_sh_finalize_removes_journal_and_staging_keeps_snapshot() {
    run_sh("finalize_removes_journal_and_staging_keeps_snapshot").await;
}

#[cfg(unix)]
#[tokio::test]
async fn conformance_sh_discard_interrupted_touches_no_collection_file() {
    run_sh("discard_interrupted_touches_no_collection_file").await;
}

#[cfg(unix)]
#[tokio::test]
async fn conformance_sh_fetch_snapshot_copies_with_hashes() {
    run_sh("fetch_snapshot_copies_with_hashes").await;
}

#[cfg(unix)]
#[tokio::test]
async fn conformance_sh_read_record_absent_is_none() {
    run_sh("read_record_absent_is_none").await;
}

#[cfg(unix)]
#[tokio::test]
async fn conformance_sh_probe_reports_writable_without_touching_the_collection() {
    run_sh("probe_reports_writable_without_touching_the_collection").await;
}

#[cfg(unix)]
#[tokio::test]
async fn conformance_sh_replace_file() {
    run_sh("replace_file").await;
}

#[cfg(unix)]
#[tokio::test]
async fn conformance_sh_delete_file_and_emptied_dirs() {
    run_sh("delete_file_and_emptied_dirs").await;
}

#[cfg(unix)]
#[tokio::test]
async fn conformance_sh_delete_emptying_a_pair_tag_type_removes_its_type_folder() {
    run_sh("delete_emptying_a_pair_tag_type_removes_its_type_folder").await;
}

#[cfg(unix)]
#[tokio::test]
async fn conformance_sh_restore_removes_a_created_pair_tag_type_folder() {
    run_sh("restore_removes_a_created_pair_tag_type_folder").await;
}

#[cfg(unix)]
#[tokio::test]
async fn conformance_sh_ledger_swap_and_restore() {
    run_sh("ledger_swap_and_restore").await;
}

#[cfg(unix)]
#[tokio::test]
async fn conformance_sh_pre_image_mismatch_aborts_before_any_move() {
    run_sh("pre_image_mismatch_aborts_before_any_move").await;
}

#[cfg(unix)]
#[tokio::test]
async fn conformance_sh_journal_present_refuses() {
    run_sh("journal_present_refuses").await;
}

#[cfg(unix)]
#[tokio::test]
async fn conformance_sh_self_move_refused() {
    run_sh("self_move_refused").await;
}

#[cfg(unix)]
#[tokio::test]
async fn conformance_sh_gateway_owned_file_refused() {
    run_sh("gateway_owned_file_refused").await;
}

#[cfg(unix)]
#[tokio::test]
async fn conformance_sh_directory_where_file_goes_is_stale() {
    run_sh("directory_where_file_goes_is_stale").await;
}

#[cfg(unix)]
#[tokio::test]
async fn conformance_sh_symlinked_target_dir_is_refused() {
    run_sh("symlinked_target_dir_is_refused").await;
}

#[cfg(unix)]
#[tokio::test]
async fn conformance_sh_restore_twice_is_idempotent() {
    run_sh("restore_twice_is_idempotent").await;
}

#[cfg(unix)]
#[tokio::test]
async fn conformance_sh_core_migrate_mode_unit_in_one_commit() {
    run_sh("core_migrate_mode_unit_in_one_commit").await;
}

#[cfg(unix)]
#[tokio::test]
async fn conformance_sh_core_restore_migration_puts_mode_back() {
    run_sh("core_restore_migration_puts_mode_back").await;
}

#[cfg(unix)]
#[tokio::test]
async fn conformance_sh_core_replace_checks_pre_image() {
    run_sh("core_replace_checks_pre_image").await;
}

#[cfg(unix)]
#[tokio::test]
async fn conformance_sh_core_delete_keeps_core_type_folder() {
    run_sh("core_delete_keeps_core_type_folder").await;
}

#[cfg(unix)]
#[tokio::test]
async fn conformance_sh_core_root_absent_never_created() {
    run_sh("core_root_absent_never_created").await;
}

#[cfg(unix)]
#[tokio::test]
async fn conformance_sh_core_key_outside_tag_types_refused() {
    run_sh("core_key_outside_tag_types_refused").await;
}

#[cfg(unix)]
#[tokio::test]
async fn conformance_sh_core_probe_checks_core_root() {
    run_sh("core_probe_checks_core_root").await;
}

#[cfg(unix)]
#[tokio::test]
async fn conformance_sh_core_restore_created_only_without_core_root() {
    run_sh("core_restore_created_only_without_core_root").await;
}

#[cfg(unix)]
#[tokio::test]
async fn conformance_sh_core_probe_refuses_unsafe_type_folder() {
    run_sh("core_probe_refuses_unsafe_type_folder").await;
}

#[cfg(unix)]
#[tokio::test]
async fn conformance_sh_core_probe_walks_every_folder_on_a_touched_path() {
    run_sh("core_probe_walks_every_folder_on_a_touched_path").await;
}

/// A moved file is 0644 and a directory the commit created is 0755, even when
/// the staged copy was 0600 (research A6; unproven against a live Linux
/// gateway host, which the README states).
#[cfg(unix)]
#[tokio::test]
async fn sh_moved_files_are_0644() {
    use std::os::unix::fs::PermissionsExt;
    let c = Ctx::sh();
    let batch = c.batch(RUN, &[(FILE_A, br#"{"a":1}"#)], &[], None);
    let prepared = c
        .host
        .prepare(&batch.spec, &batch.tree)
        .await
        .expect("prepare");
    let staged = c.staging_dir(RUN).join("files").join(FILE_A);
    std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o600)).expect("chmod");
    let report = c.host.commit(&prepared).await.expect("commit");
    assert_eq!(report.phase, JournalPhase::Written, "{report:?}");
    let mode = |rel: &str| {
        std::fs::metadata(c.collection().join(rel))
            .expect("meta")
            .permissions()
            .mode()
            & 0o777
    };
    assert_eq!(mode(FILE_A), 0o644, "the moved file");
    for dir in [
        "ignition",
        "ignition/tag-provider",
        "ignition/tag-provider/default",
    ] {
        assert_eq!(mode(dir), 0o755, "{dir}");
    }
}

/// A target made unwritable after `prepare` fails the commit naming that
/// entry's index at phase `writing`; `restore` returns the pre-run listing.
#[cfg(unix)]
#[tokio::test]
async fn sh_failed_move_reports_index() {
    use std::os::unix::fs::PermissionsExt;
    if rustix_is_root() {
        return; // root ignores directory modes
    }
    const A: &str = "ignition/tag-provider/a/config.json";
    const B: &str = "ignition/tag-provider/b/config.json";
    let c = Ctx::sh();
    c.seed(A, b"old a");
    c.seed(B, b"old b");
    let before = c.listing();
    let batch = c.batch(RUN, &[(A, b"new a"), (B, b"new b")], &[], None);
    let prepared = c
        .host
        .prepare(&batch.spec, &batch.tree)
        .await
        .expect("prepare");
    let locked = c.collection().join("ignition/tag-provider/b");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).expect("lock");

    let report = c.host.commit(&prepared).await.expect("commit");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).expect("unlock");
    assert_eq!(report.phase, JournalPhase::Writing, "{report:?}");
    assert_eq!(report.moved, vec![0], "{report:?}");
    let failure = report.failure.clone().expect("a failure");
    assert!(!report.deadline, "no budget was set: {report:?}");
    assert!(failure.contains("write 1"), "{failure}");
    assert!(
        !failure.contains("config.json"),
        "no path in the reason: {failure}"
    );
    assert_eq!(c.listing().get(A), Some(&sha256_hex(b"new a")));
    assert_eq!(c.listing().get(B), Some(&sha256_hex(b"old b")));

    let record = c.record(RUN).expect("record");
    let restored = c.host.restore(&record).await.expect("restore");
    assert!(restored.failure.is_none(), "{restored:?}");
    assert_eq!(c.listing(), before, "restore returns the pre-run listing");
}

/// Review WR-04: a held target is retried one second apart, and the retries
/// are bounded by the commit's time budget, not only by their count. With a
/// budget of one second the script stops before the second retry sleep, and
/// says so (`deadline`), so the engine can restore under the lock it still
/// holds. Nothing after the stop is moved.
#[cfg(unix)]
#[tokio::test]
async fn sh_commit_stops_when_its_time_budget_runs_out() {
    use std::os::unix::fs::PermissionsExt;
    if rustix_is_root() {
        return; // root ignores directory modes
    }
    const A: &str = "ignition/tag-provider/a/config.json";
    const B: &str = "ignition/tag-provider/b/config.json";
    const C: &str = "ignition/tag-provider/c/config.json";
    let c = Ctx::sh();
    c.seed(A, b"old a");
    c.seed(B, b"old b");
    c.seed(C, b"old c");
    let before = c.listing();
    let mut batch = c.batch(
        RUN,
        &[(A, b"new a"), (B, b"new b"), (C, b"new c")],
        &[],
        None,
    );
    batch.spec.commit_budget_s = Some(1);
    let prepared = c
        .host
        .prepare(&batch.spec, &batch.tree)
        .await
        .expect("prepare");
    let locked = c.collection().join("ignition/tag-provider/b");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).expect("lock");

    let started = std::time::Instant::now();
    let report = c.host.commit(&prepared).await.expect("commit");
    let took = started.elapsed();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).expect("unlock");

    assert!(report.deadline, "{report:?}");
    assert_eq!(report.phase, JournalPhase::Writing, "{report:?}");
    // A slow start can spend the second before the first write, so the stop
    // is at write 0 or write 1; nothing after it is moved either way.
    assert!(report.moved.len() <= 1, "{report:?}");
    let failure = report.failure.clone().expect("a failure");
    assert!(
        (failure.contains("write 0") || failure.contains("write 1"))
            && failure.contains("time budget"),
        "{failure}"
    );
    assert!(!failure.contains("config.json"), "no path: {failure}");
    // Three retries one second apart would take over three seconds.
    assert!(took < std::time::Duration::from_millis(2900), "{took:?}");
    assert_eq!(
        c.listing().get(C),
        Some(&sha256_hex(b"old c")),
        "never reached"
    );

    let record = c.record(RUN).expect("record");
    let restored = c.host.restore(&record).await.expect("restore");
    assert!(restored.failure.is_none(), "{restored:?}");
    assert_eq!(c.listing(), before, "restore returns the pre-run listing");
}

// ---- the gateway account's ACL entry (D-G1) -------------------------------------
//
// A Linux gateway can run as an account that is neither root nor the deploy
// account (ssh lands as root, the gateway runs as `ignition`). `commit.sh` then
// gives that account a named ACL entry on every file it puts in a collection
// and on every directory it makes there. A developer machine has no `setfacl`
// (macOS) and cannot hand a directory to another account, so these rows put
// shims first on `sh`'s PATH: `ls -ldn` answers the owner uid, and `setfacl`
// and `getfacl` record each call.

/// The uid the shims make the gateway run as.
#[cfg(unix)]
const GATEWAY_UID: &str = "4242";

/// A path whose two folders below `ignition` the commit has to make.
#[cfg(unix)]
const ACL_NEW: &str = "ignition/tag-group/fast/config.json";

/// What the `getfacl` shim answers: an entry with effective `rw-` on a file and
/// `rwx` on a directory, one whose effective rights lack `w`, and none at all.
#[cfg(unix)]
const ACL_RW_FILE: &str =
    "# file: f\nuser::rw-\nuser:4242:rw-\ngroup::r--\nmask::rw-\nother::r--\n";
#[cfg(unix)]
const ACL_RW_DIR: &str = "# file: d\nuser::rwx\nuser:4242:rwx\ngroup::r-x\nmask::rwx\nother::r-x\ndefault:user::rwx\ndefault:user:4242:rwx\n";
#[cfg(unix)]
const ACL_RO_FILE: &str =
    "# file: f\nuser::rw-\nuser:4242:rw-\t#effective:r--\ngroup::r--\nmask::r--\nother::r--\n";
#[cfg(unix)]
const ACL_RO_DIR: &str =
    "# file: d\nuser::rwx\nuser:4242:rwx #effective:r-x\ngroup::r-x\nmask::r-x\nother::r-x\n";
#[cfg(unix)]
const ACL_NONE: &str = "# file: f\nuser::rw-\ngroup::r--\nother::r--\n";

/// Every program `commit.sh` and its stub run, for a PATH that holds nothing
/// else.
#[cfg(unix)]
const HOST_TOOLS: &[&str] = &[
    "sh",
    "cat",
    "sha256sum",
    "shasum",
    "date",
    "rm",
    "cp",
    "chmod",
    "mv",
    "mkdir",
    "rmdir",
    "ln",
    "sleep",
    "id",
    "ls",
    "dirname",
];

/// Runs the real processes with `dir` first on `sh`'s PATH, or, with `only`,
/// as the whole of it (a host that lacks a program).
#[cfg(unix)]
struct ShimPath {
    dir: PathBuf,
    only: bool,
}

#[cfg(unix)]
#[async_trait::async_trait]
impl ignition_core::deploy::transport::process::ProcessRunner for ShimPath {
    async fn run(
        &self,
        program: &std::ffi::OsStr,
        args: &[std::ffi::OsString],
        stdin: Option<Vec<u8>>,
        timeout: std::time::Duration,
    ) -> ignition_core::deploy::transport::process::ProcessOutput {
        if self.only && program == "sh" {
            let mut wrapped = vec![
                std::ffi::OsString::from(format!("PATH={}", self.dir.display())),
                std::ffi::OsString::from("/bin/sh"),
            ];
            wrapped.extend(args.iter().cloned());
            return TokioProcessRunner
                .run(std::ffi::OsStr::new("env"), &wrapped, stdin, timeout)
                .await;
        }
        let (program, args) = common::posix_exec::shimmed_with(program, args, Some(&self.dir));
        TokioProcessRunner
            .run(&program, &args, stdin, timeout)
            .await
    }
}

/// Shims for a gateway that runs as `uid` (`""` keeps the real owner):
/// `ls -ldn` answers that uid for any path, and `setfacl` and `getfacl` append
/// each call to `setfacl.log` and `getfacl.log`. A `setfacl` line names its
/// target by the physical path it resolves to at that moment (a relative
/// target, or one reached through a swapped symlink, shows where the entry
/// really went) and ends with the mode `ls -ld` shows for it (`absent` when
/// there is none), so a row sees which copy took the entry and that its mode
/// was set first. While a `setfacl.fail-dirs` file exists in the shim
/// directory, `setfacl` fails on every directory but the readiness probe's.
/// `getfacl` answers what `file` or `dir` holds.
#[cfg(unix)]
fn acl_shims(uid: &str, file: &str, dir: &str) -> common::posix_exec::Shims {
    let shims = common::posix_exec::Shims::new();
    if !uid.is_empty() {
        owner_shim(&shims, uid, "*");
    }
    shims.add(
        "setfacl",
        "o=''; n=$#; i=0\n\
         for a; do i=$((i+1)); if [ $i -lt $n ]; then o=\"$o$a \"; else p=$a; fi; done\n\
         case $p in */*) d=${p%/*} b=${p##*/} ;; *) d=. b=$p ;; esac\n\
         at=$(cd -P -- \"${d:-/}\" 2>/dev/null && pwd -P)/$b\n\
         m=$(\"$(real ls)\" -ld \"$p\" 2>/dev/null) && m=${m%% *} || m=absent\n\
         echo \"$o$at $m\" >> \"$(dirname \"$0\")/setfacl.log\"\n\
         if [ -e \"$(dirname \"$0\")/setfacl.fail-dirs\" ] && [ -d \"$p\" ] && \
         [ \"${at#*/.ign-acl-}\" = \"$at\" ]; then exit 1; fi",
    );
    shims.add(
        "getfacl",
        "for a; do p=$a; done\n\
         echo \"$*\" >> \"$(dirname \"$0\")/getfacl.log\"\n\
         if [ -d \"$p\" ]; then cat \"$(dirname \"$0\")/getfacl.dir\"; \
         else cat \"$(dirname \"$0\")/getfacl.file\"; fi",
    );
    shims.data("getfacl.file", file);
    shims.data("getfacl.dir", dir);
    shims
}

/// An `ls` shim whose `-ldn` answers `uid` for a path matching the `case`
/// pattern `pattern`, and the real owner for any other.
#[cfg(unix)]
fn owner_shim(shims: &common::posix_exec::Shims, uid: &str, pattern: &str) {
    shims.add(
        "ls",
        &format!(
            "case $1:$3 in -ldn:{pattern}) printf 'drwxr-xr-x 2 {uid} {uid} 64 Jan  1 00:00 %s\\n' \"$3\";; \
             *) exec \"$(real ls)\" \"$@\";; esac"
        ),
    );
}

/// Each of `tools` that `shims` does not stand in for, linked to the real
/// program, so the shim directory can be the whole PATH.
#[cfg(unix)]
fn link_tools(shims: &common::posix_exec::Shims, tools: &[&str]) {
    for tool in tools {
        let at = shims.path().join(tool);
        if at.exists() {
            continue;
        }
        let found = std::process::Command::new("sh")
            .args(["-c", &format!("command -v {tool}")])
            .output()
            .expect("sh");
        let target = String::from_utf8_lossy(&found.stdout).trim().to_string();
        if found.status.success() && target.starts_with('/') {
            std::os::unix::fs::symlink(&target, &at).expect("link");
        }
    }
}

/// The physical path of `path`, as the `setfacl` shim logs it.
#[cfg(unix)]
fn physical(path: &Path) -> String {
    std::fs::canonicalize(path)
        .expect("canonical path")
        .display()
        .to_string()
}

/// The lines a shim logged, in order (none when it never ran).
#[cfg(unix)]
fn shim_log(shims: &common::posix_exec::Shims, name: &str) -> Vec<String> {
    std::fs::read_to_string(shims.path().join(name))
        .map(|text| text.lines().map(str::to_string).collect())
        .unwrap_or_default()
}

/// The `setfacl` calls split into the readiness probe's (a `.ign-acl-` stage)
/// and the rest.
#[cfg(unix)]
fn acl_calls(shims: &common::posix_exec::Shims) -> (Vec<String>, Vec<String>) {
    shim_log(shims, "setfacl.log")
        .into_iter()
        .partition(|line| line.contains("/.ign-acl-"))
}

/// A [`Ctx::sh`] whose `sh` runs with the shims of `shims` (see [`ShimPath`]).
#[cfg(unix)]
fn sh_ctx_with(shims: &common::posix_exec::Shims, only: bool) -> Ctx {
    let data = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(data.path().join("config/resources").join(MODE)).expect("collection");
    let host = sh_host_with(
        data.path(),
        Arc::new(ShimPath {
            dir: shims.path().to_path_buf(),
            only,
        }),
    );
    Ctx {
        host: Box::new(host),
        data,
    }
}

/// The detail of a `transport_failed`.
#[cfg(unix)]
fn failed_detail(err: ignition_core::error::CoreError) -> String {
    match err {
        ignition_core::error::CoreError::TransportFailed { detail, .. } => detail,
        other => panic!("expected transport_failed, got {other:?}"),
    }
}

/// D-G1: a gateway that runs as an account that is neither root nor the
/// deploy account gets a named ACL entry on each file the commit puts in
/// place, set on the staged copy after its mode and before the move, and on
/// each directory the commit makes, access and default; the directories that
/// were already there are left alone. The commit first proves the step on a
/// probe file and a probe directory in its own staging directory and removes
/// them. The restore gives the copy it puts back the same entry.
#[cfg(unix)]
#[tokio::test]
async fn sh_gateway_account_gets_an_acl_entry_on_what_the_commit_puts_in_place() {
    use std::os::unix::fs::PermissionsExt;
    let shims = acl_shims(GATEWAY_UID, ACL_RW_FILE, ACL_RW_DIR);
    let c = sh_ctx_with(&shims, false);
    c.seed(FILE_B, b"old b");
    let before = c.listing();
    let batch = c.batch(RUN, &[(FILE_B, b"new b"), (ACL_NEW, b"{}")], &[], None);
    let prepared = c
        .host
        .prepare(&batch.spec, &batch.tree)
        .await
        .expect("prepare");
    for rel in [FILE_B, ACL_NEW] {
        let staged = c.staging_dir(RUN).join("files").join(rel);
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o600)).expect("chmod");
    }
    assert!(
        shim_log(&shims, "setfacl.log").is_empty(),
        "the upload and its verify set no ACL"
    );

    let report = c.host.commit(&prepared).await.expect("commit");
    assert_eq!(report.phase, JournalPhase::Written, "{report:?}");
    assert_eq!(report.moved, vec![0, 1], "{report:?}");
    assert_eq!(c.listing().get(FILE_B), Some(&sha256_hex(b"new b")));
    assert_eq!(c.listing().get(ACL_NEW), Some(&sha256_hex(b"{}")));

    let staging = physical(&c.staging_dir(RUN));
    let coll = physical(&c.collection());
    let (probe, set) = acl_calls(&shims);
    // the readiness probe: one file and one directory in the staging directory
    assert_eq!(probe.len(), 2, "{probe:?}");
    assert!(
        probe
            .iter()
            .any(|l| l.starts_with("-P -m u:4242:rw ")
                && l.contains(&format!("{staging}/.ign-acl-"))),
        "the probe file: {probe:?}"
    );
    assert!(
        probe
            .iter()
            .any(|l| l.starts_with("-P -m u:4242:rwx,d:u:4242:rwx ")
                && l.contains(&format!("{staging}/.ign-acl-"))),
        "the probe directory: {probe:?}"
    );
    let read_back = shim_log(&shims, "getfacl.log");
    assert_eq!(read_back.len(), 2, "both read back: {read_back:?}");
    assert!(read_back.iter().all(|l| l.contains("/.ign-acl-")));
    assert!(
        !tree_names(&c.staging_dir(RUN))
            .iter()
            .any(|n| n.contains(".ign-acl-")),
        "the probe is removed"
    );
    // each file, on its staged copy, with the mode already 0644
    for rel in [FILE_B, ACL_NEW] {
        let want = format!("-P -m u:4242:rw {staging}/files/{rel} -rw-r--r--");
        assert!(set.iter().any(|l| l.starts_with(&want)), "{want}: {set:?}");
    }
    // each directory the commit made, access and default
    for rel in ["ignition/tag-group", "ignition/tag-group/fast"] {
        let want = format!("-P -m u:4242:rwx,d:u:4242:rwx {coll}/{rel} d");
        assert!(set.iter().any(|l| l.starts_with(&want)), "{want}: {set:?}");
    }
    assert_eq!(set.len(), 4, "only what the commit put in place: {set:?}");
    assert!(
        !tree_names(&c.collection())
            .iter()
            .any(|n| n.contains(".ign-")),
        "nothing of the probe is in the collection"
    );

    // the restore removes the new file and puts the old one back through a
    // copy that takes the entry before its move
    std::fs::remove_file(shims.path().join("setfacl.log")).expect("rm log");
    let record = c.record(RUN).expect("record");
    let restored = c.host.restore(&record).await.expect("restore");
    assert!(restored.failure.is_none(), "{restored:?}");
    assert_eq!(c.listing(), before, "restore returns the pre-run listing");
    let (probe, set) = acl_calls(&shims);
    assert_eq!(
        probe.len(),
        2,
        "the restore proves the step first: {probe:?}"
    );
    assert_eq!(set.len(), 1, "{set:?}");
    assert!(
        set[0].starts_with("-P -m u:4242:rw ") && set[0].contains("/restore.ign-tmp -rw-r--r--"),
        "{set:?}"
    );
}

/// D-G1: the gateway account is the owner of `config/resources`, which the
/// script never creates. A commit that has to make the mode collection gives
/// that account the entry on the collection and on every folder below it, and
/// so does every later run: the collection the first run made belongs to the
/// deploy account, and the next commit and its restore still give the
/// gateway account the entry on each file they put in place.
#[cfg(unix)]
#[tokio::test]
async fn sh_gateway_account_gets_an_acl_entry_on_a_collection_the_commit_makes() {
    let shims = acl_shims("", ACL_RW_FILE, ACL_RW_DIR);
    // only config/resources is the gateway account's; everything else keeps
    // its real owner, the deploy account
    owner_shim(&shims, GATEWAY_UID, "*/config/resources");
    let c = sh_ctx_with(&shims, false);
    std::fs::remove_dir(c.collection()).expect("no collection");
    let batch = c.batch(RUN, &[(FILE_A, b"{}")], &[], None);
    let report = c.apply(&batch).await;
    assert_eq!(report.phase, JournalPhase::Written, "{report:?}");
    assert_eq!(c.listing().get(FILE_A), Some(&sha256_hex(b"{}")));

    let coll = physical(&c.collection());
    let (probe, set) = acl_calls(&shims);
    assert_eq!(probe.len(), 2, "{probe:?}");
    for rel in [
        "",
        "/ignition",
        "/ignition/tag-provider",
        "/ignition/tag-provider/default",
    ] {
        let want = format!("-P -m u:4242:rwx,d:u:4242:rwx {coll}{rel} d");
        assert!(set.iter().any(|l| l.starts_with(&want)), "{want}: {set:?}");
    }
    assert_eq!(set.len(), 5, "four directories and the file: {set:?}");

    // a second run, on the collection the first one made
    let record = c.record(RUN).expect("record");
    c.host.finalize(&record).await.expect("finalize");
    std::fs::remove_file(shims.path().join("setfacl.log")).expect("rm log");
    let before = c.listing();
    let batch = c.batch(RUN2, &[(FILE_A, b"{\"a\":1}"), (FILE_B, b"{}")], &[], None);
    let report = c.apply(&batch).await;
    assert_eq!(report.phase, JournalPhase::Written, "{report:?}");
    let staging = physical(&c.staging_dir(RUN2));
    let (probe, set) = acl_calls(&shims);
    assert_eq!(probe.len(), 2, "the second run proves the step: {probe:?}");
    for rel in [FILE_A, FILE_B] {
        let want = format!("-P -m u:4242:rw {staging}/files/{rel} -rw-r--r--");
        assert!(set.iter().any(|l| l.starts_with(&want)), "{want}: {set:?}");
    }
    assert_eq!(set.len(), 2, "the two files, no new directory: {set:?}");

    // and its restore
    std::fs::remove_file(shims.path().join("setfacl.log")).expect("rm log");
    let record = c.record(RUN2).expect("record");
    let restored = c.host.restore(&record).await.expect("restore");
    assert!(restored.failure.is_none(), "{restored:?}");
    assert_eq!(c.listing(), before, "restore returns the pre-run listing");
    let (probe, set) = acl_calls(&shims);
    assert_eq!(probe.len(), 2, "the restore proves the step: {probe:?}");
    assert_eq!(set.len(), 1, "{set:?}");
    assert!(
        set[0].starts_with("-P -m u:4242:rw ") && set[0].contains("/restore.ign-tmp -rw-r--r--"),
        "{set:?}"
    );
}

/// D-G1: the entry on a directory the script makes cannot be carried outside
/// the collection by a symlink swapped in on its path. Here the account that
/// owns the collection, as soon as `ignition/tag-group` is made, moves
/// `ignition` aside and puts a symlink to an outside directory, which holds a
/// real `tag-group`, in its place. The entry lands on the directory the
/// script made, never outside, and the commit makes nothing below the
/// symlink.
#[cfg(unix)]
#[tokio::test]
async fn sh_gateway_account_entry_never_follows_a_swapped_symlink() {
    let shims = acl_shims(GATEWAY_UID, ACL_RW_FILE, ACL_RW_DIR);
    let outside = tempfile::tempdir().expect("outside");
    std::fs::create_dir(outside.path().join("tag-group")).expect("outside tag-group");
    let out = physical(outside.path());
    // after the first directory made below `ignition`, swap `ignition` once
    shims.add(
        "mkdir",
        &format!(
            "\"$(real mkdir)\" \"$@\" || exit $?\n\
             for a; do p=$a; done\n\
             case $p in */*) d=${{p%/*}} ;; *) d=. ;; esac\n\
             d=$(cd -P -- \"$d\" && pwd -P)\n\
             s=\"$(dirname \"$0\")/swapped\"\n\
             case $d in */config/resources/*/ignition) [ -e \"$s\" ] || {{\n\
               : > \"$s\"; \"$(real mv)\" \"$d\" \"$d.moved\" && \"$(real ln)\" -s \"{out}\" \"$d\"; }} ;; esac"
        ),
    );
    let c = sh_ctx_with(&shims, false);
    c.seed(FILE_B, b"old b");
    let coll = physical(&c.collection());
    let batch = c.batch(RUN, &[(ACL_NEW, b"{}")], &[], None);
    let prepared = c
        .host
        .prepare(&batch.spec, &batch.tree)
        .await
        .expect("prepare");
    let _ = c.host.commit(&prepared).await;
    assert!(shims.path().join("swapped").exists(), "the swap happened");

    let (_, set) = acl_calls(&shims);
    assert!(
        !set.iter().any(|l| l.contains(&out)),
        "no entry outside the collection: {set:?}"
    );
    let want = format!("-P -m u:4242:rwx,d:u:4242:rwx {coll}/ignition.moved/tag-group d");
    assert!(
        set.iter().any(|l| l.starts_with(&want)),
        "the entry is on the directory the script made: {want}: {set:?}"
    );
    assert!(
        std::fs::read_dir(outside.path().join("tag-group"))
            .expect("outside tag-group")
            .next()
            .is_none(),
        "nothing was made below the symlink"
    );
}

/// D-G1: the collection itself is no anchor once it has been swapped. Here the
/// account that owns `config/resources`, as soon as `ignition/tag-group` is
/// made, moves the mode collection aside and puts a symlink in its place to an
/// outside directory whose path also ends in `config/resources/<mode>` and
/// holds a real `ignition/tag-group`. The physical path of `config/resources`
/// is recorded when the gateway account is read, so the next directory is
/// refused instead of being made and given the entry outside.
#[cfg(unix)]
#[tokio::test]
async fn sh_gateway_account_entry_never_follows_a_swapped_collection() {
    let shims = acl_shims(GATEWAY_UID, ACL_RW_FILE, ACL_RW_DIR);
    let outside = tempfile::tempdir().expect("outside");
    let other = outside.path().join("config/resources").join(MODE);
    std::fs::create_dir_all(other.join("ignition/tag-group")).expect("outside collection");
    let out = physical(outside.path());
    let other_coll = physical(&other);
    // after the first directory made below `ignition`, swap the collection once
    shims.add(
        "mkdir",
        &format!(
            "\"$(real mkdir)\" \"$@\" || exit $?\n\
             for a; do p=$a; done\n\
             case $p in */*) d=${{p%/*}} ;; *) d=. ;; esac\n\
             d=$(cd -P -- \"$d\" && pwd -P)\n\
             s=\"$(dirname \"$0\")/swapped\"\n\
             case $d in */config/resources/*/ignition) [ -e \"$s\" ] || {{\n\
               c=${{d%/ignition}}; : > \"$s\"; \"$(real mv)\" \"$c\" \"$c.moved\" && \"$(real ln)\" -s \"{other_coll}\" \"$c\"; }} ;; esac"
        ),
    );
    let c = sh_ctx_with(&shims, false);
    c.seed(FILE_B, b"old b");
    let batch = c.batch(RUN, &[(ACL_NEW, b"{}")], &[], None);
    let prepared = c
        .host
        .prepare(&batch.spec, &batch.tree)
        .await
        .expect("prepare");
    let _ = c.host.commit(&prepared).await;
    assert!(shims.path().join("swapped").exists(), "the swap happened");

    let (_, set) = acl_calls(&shims);
    assert!(
        !set.iter().any(|l| l.contains(&out)),
        "no entry outside the collection: {set:?}"
    );
    assert!(
        std::fs::read_dir(other.join("ignition/tag-group"))
            .expect("outside tag-group")
            .next()
            .is_none(),
        "nothing was made in the outside collection"
    );
}

/// D-G1: a directory that is made but cannot take the entry is removed again,
/// so a later run never finds it in place without the entry.
#[cfg(unix)]
#[tokio::test]
async fn sh_gateway_account_directory_without_its_entry_is_removed() {
    let shims = acl_shims(GATEWAY_UID, ACL_RW_FILE, ACL_RW_DIR);
    shims.data("setfacl.fail-dirs", "");
    let c = sh_ctx_with(&shims, false);
    c.seed(FILE_B, b"old b");
    let batch = c.batch(RUN, &[(ACL_NEW, b"{}")], &[], None);
    let prepared = c
        .host
        .prepare(&batch.spec, &batch.tree)
        .await
        .expect("prepare");
    let outcome = c.host.commit(&prepared).await;
    let shown = format!("{outcome:?}");
    assert!(
        shown.contains("cannot give the gateway account access to a new directory"),
        "{shown}"
    );
    assert!(
        !c.collection().join("ignition/tag-group").exists(),
        "the directory that took no entry is gone"
    );
    assert!(!c.listing().contains_key(ACL_NEW), "nothing was moved");
}

/// D-G1, fail closed: with no `setfacl` on the host, the preflight probe
/// reports it, and a commit refuses before its journal, its snapshot or any
/// move; a restore that would put a file back refuses before it touches the
/// journal. The upload and its verify need no ACL.
#[cfg(unix)]
#[tokio::test]
async fn sh_gateway_account_without_setfacl_refuses_before_any_write() {
    let shims = acl_shims(GATEWAY_UID, ACL_RW_FILE, ACL_RW_DIR);
    std::fs::remove_file(shims.path().join("setfacl")).expect("no setfacl");
    link_tools(&shims, HOST_TOOLS);
    let c = sh_ctx_with(&shims, true);
    c.seed(FILE_B, b"old b");
    let before = (c.listing(), tree_names(&c.collection()));

    let report = c.host.probe().await.expect("probe");
    assert!(!report.writable, "{report:?}");
    assert!(
        report.problems.iter().any(|p| p.contains("setfacl")),
        "{report:?}"
    );

    let batch = c.batch(RUN, &[(FILE_B, b"new b"), (ACL_NEW, b"{}")], &[], None);
    let prepared = c
        .host
        .prepare(&batch.spec, &batch.tree)
        .await
        .expect("the upload needs no ACL");
    let why = failed_detail(c.host.commit(&prepared).await.expect_err("no setfacl"));
    assert!(why.contains("setfacl"), "{why}");
    assert!(why.contains("nothing was changed"), "{why}");
    assert!(c.journal().is_none(), "no journal");
    assert!(!c.snapshot_dir(RUN).exists(), "no snapshot");
    assert_eq!((c.listing(), tree_names(&c.collection())), before);
    assert!(
        shim_log(&shims, "getfacl.log").is_empty(),
        "refused before the probe"
    );

    // a run committed while the host had setfacl, restored after it lost it
    let full = acl_shims(GATEWAY_UID, ACL_RW_FILE, ACL_RW_DIR);
    let with = sh_host_with(
        c.root(),
        Arc::new(ShimPath {
            dir: full.path().to_path_buf(),
            only: false,
        }),
    );
    let batch = c.batch(RUN2, &[(FILE_B, b"new b")], &[], None);
    let prepared = with
        .prepare(&batch.spec, &batch.tree)
        .await
        .expect("prepare");
    let report = with.commit(&prepared).await.expect("commit");
    assert_eq!(report.phase, JournalPhase::Written, "{report:?}");
    let record = c.record(RUN2).expect("record");
    let why = failed_detail(c.host.restore(&record).await.expect_err("no setfacl"));
    assert!(why.contains("setfacl"), "{why}");
    assert!(why.contains("nothing was changed"), "{why}");
    assert_eq!(
        c.journal().expect("journal").phase,
        JournalPhase::Written,
        "the journal is not moved to restoring"
    );
    assert_eq!(c.listing().get(FILE_B), Some(&sha256_hex(b"new b")));
}

/// D-G1, fail closed: an entry that `getfacl` does not read back with
/// effective write access (on the probe file or the probe directory), or not
/// at all, is reported by the probe and refuses the commit before any write.
#[cfg(unix)]
#[tokio::test]
async fn sh_gateway_account_without_effective_write_refuses_before_any_write() {
    for (file, dir, label) in [
        (ACL_RO_FILE, ACL_RW_DIR, "file r--"),
        (ACL_RW_FILE, ACL_RO_DIR, "directory r-x"),
        (ACL_NONE, ACL_RW_DIR, "no entry"),
    ] {
        let shims = acl_shims(GATEWAY_UID, file, dir);
        let c = sh_ctx_with(&shims, false);
        c.seed(FILE_B, b"old b");
        let before = (c.listing(), tree_names(&c.collection()));
        let report = c.host.probe().await.expect("probe");
        assert!(!report.writable, "{label}: {report:?}");
        assert!(
            report
                .problems
                .iter()
                .any(|p| p.contains("effective write access")),
            "{label}: {report:?}"
        );
        let batch = c.batch(RUN, &[(FILE_B, b"new b")], &[], None);
        let prepared = c
            .host
            .prepare(&batch.spec, &batch.tree)
            .await
            .expect("prepare");
        let why = failed_detail(c.host.commit(&prepared).await.expect_err(label));
        assert!(why.contains("effective write access"), "{label}: {why}");
        assert!(why.contains("nothing was changed"), "{label}: {why}");
        assert!(c.journal().is_none(), "{label}: no journal");
        assert_eq!(
            (c.listing(), tree_names(&c.collection())),
            before,
            "{label}"
        );
        let (_, set) = acl_calls(&shims);
        assert!(set.is_empty(), "{label}: only the probe: {set:?}");
        assert!(
            !tree_names(&c.staging_dir(RUN))
                .iter()
                .any(|n| n.contains(".ign-acl-")),
            "{label}: the probe is removed"
        );
    }
}

/// D-G1: a gateway that runs as root, or as the deploy account itself, needs no
/// entry. The probe, the commit and the restore call neither `setfacl` nor
/// `getfacl`, and a host that has neither works exactly as before.
#[cfg(unix)]
#[tokio::test]
async fn sh_gateway_account_root_or_deploy_account_sets_no_acl() {
    async fn round_trip(c: &Ctx, label: &str) {
        let report = c.host.probe().await.expect("probe");
        assert!(report.writable, "{label}: {report:?}");
        c.seed(FILE_B, b"old b");
        let before = c.listing();
        let batch = c.batch(RUN, &[(FILE_B, b"new b"), (ACL_NEW, b"{}")], &[], None);
        let report = c.apply(&batch).await;
        assert_eq!(report.phase, JournalPhase::Written, "{label}: {report:?}");
        assert_eq!(report.moved, vec![0, 1], "{label}");
        let record = c.record(RUN).expect("record");
        let restored = c.host.restore(&record).await.expect("restore");
        assert!(restored.failure.is_none(), "{label}: {restored:?}");
        assert_eq!(c.listing(), before, "{label}");
    }
    // "" keeps the real owner of the temp directory: the deploy account
    for uid in ["0", ""] {
        let label = format!("uid {uid:?}");
        let shims = acl_shims(uid, ACL_RW_FILE, ACL_RW_DIR);
        let c = sh_ctx_with(&shims, false);
        round_trip(&c, &label).await;
        assert!(
            shim_log(&shims, "setfacl.log").is_empty(),
            "{label}: no setfacl call"
        );
        assert!(
            shim_log(&shims, "getfacl.log").is_empty(),
            "{label}: no getfacl call"
        );

        let bare = acl_shims(uid, ACL_RW_FILE, ACL_RW_DIR);
        for tool in ["setfacl", "getfacl"] {
            std::fs::remove_file(bare.path().join(tool)).expect("rm tool");
        }
        link_tools(&bare, HOST_TOOLS);
        let c = sh_ctx_with(&bare, true);
        round_trip(&c, &format!("{label} without setfacl or getfacl")).await;
    }
}

// ---- the PowerShell script host (23-20) ---------------------------------------
//
// Runs only on windows-latest: `commit.ps1` is executed by the runner's own
// Windows PowerShell 5.1 through the fixed stub, and the files move over the
// runner's Win32-OpenSSH `sftp-server.exe`. Each row of the shared table runs
// against it, and the rows below are the ones where PowerShell differs from
// `sh`: a target another process holds open, the access list after a move,
// a second name for the live file, and a junction instead of a symlink.

#[cfg(windows)]
async fn run_ps(name: &str) {
    let scenario = scenarios()
        .into_iter()
        .find(|s| s.name == name)
        .unwrap_or_else(|| panic!("no row named {name}"));
    let ctx = Ctx::ps();
    (scenario.run)(&ctx).await;
}

#[cfg(windows)]
#[tokio::test]
async fn conformance_ps_add_one_file() {
    run_ps("add_one_file").await;
}

#[cfg(windows)]
#[tokio::test]
async fn conformance_ps_fingerprint_is_read_only() {
    run_ps("fingerprint_is_read_only").await;
}

#[cfg(windows)]
#[tokio::test]
async fn conformance_ps_finalize_removes_journal_and_staging_keeps_snapshot() {
    run_ps("finalize_removes_journal_and_staging_keeps_snapshot").await;
}

#[cfg(windows)]
#[tokio::test]
async fn conformance_ps_discard_interrupted_touches_no_collection_file() {
    run_ps("discard_interrupted_touches_no_collection_file").await;
}

#[cfg(windows)]
#[tokio::test]
async fn conformance_ps_fetch_snapshot_copies_with_hashes() {
    run_ps("fetch_snapshot_copies_with_hashes").await;
}

#[cfg(windows)]
#[tokio::test]
async fn conformance_ps_read_record_absent_is_none() {
    run_ps("read_record_absent_is_none").await;
}

#[cfg(windows)]
#[tokio::test]
async fn conformance_ps_probe_reports_writable_without_touching_the_collection() {
    run_ps("probe_reports_writable_without_touching_the_collection").await;
}

#[cfg(windows)]
#[tokio::test]
async fn conformance_ps_replace_file() {
    run_ps("replace_file").await;
}

#[cfg(windows)]
#[tokio::test]
async fn conformance_ps_delete_file_and_emptied_dirs() {
    run_ps("delete_file_and_emptied_dirs").await;
}

#[cfg(windows)]
#[tokio::test]
async fn conformance_ps_delete_emptying_a_pair_tag_type_removes_its_type_folder() {
    run_ps("delete_emptying_a_pair_tag_type_removes_its_type_folder").await;
}

#[cfg(windows)]
#[tokio::test]
async fn conformance_ps_restore_removes_a_created_pair_tag_type_folder() {
    run_ps("restore_removes_a_created_pair_tag_type_folder").await;
}

#[cfg(windows)]
#[tokio::test]
async fn conformance_ps_ledger_swap_and_restore() {
    run_ps("ledger_swap_and_restore").await;
}

#[cfg(windows)]
#[tokio::test]
async fn conformance_ps_pre_image_mismatch_aborts_before_any_move() {
    run_ps("pre_image_mismatch_aborts_before_any_move").await;
}

#[cfg(windows)]
#[tokio::test]
async fn conformance_ps_journal_present_refuses() {
    run_ps("journal_present_refuses").await;
}

#[cfg(windows)]
#[tokio::test]
async fn conformance_ps_self_move_refused() {
    run_ps("self_move_refused").await;
}

#[cfg(windows)]
#[tokio::test]
async fn conformance_ps_gateway_owned_file_refused() {
    run_ps("gateway_owned_file_refused").await;
}

#[cfg(windows)]
#[tokio::test]
async fn conformance_ps_directory_where_file_goes_is_stale() {
    run_ps("directory_where_file_goes_is_stale").await;
}

#[cfg(windows)]
#[tokio::test]
async fn conformance_ps_symlinked_target_dir_is_refused() {
    run_ps("symlinked_target_dir_is_refused").await;
}

#[cfg(windows)]
#[tokio::test]
async fn conformance_ps_restore_twice_is_idempotent() {
    run_ps("restore_twice_is_idempotent").await;
}

#[cfg(windows)]
#[tokio::test]
async fn conformance_ps_core_migrate_mode_unit_in_one_commit() {
    run_ps("core_migrate_mode_unit_in_one_commit").await;
}

#[cfg(windows)]
#[tokio::test]
async fn conformance_ps_core_restore_migration_puts_mode_back() {
    run_ps("core_restore_migration_puts_mode_back").await;
}

#[cfg(windows)]
#[tokio::test]
async fn conformance_ps_core_replace_checks_pre_image() {
    run_ps("core_replace_checks_pre_image").await;
}

#[cfg(windows)]
#[tokio::test]
async fn conformance_ps_core_delete_keeps_core_type_folder() {
    run_ps("core_delete_keeps_core_type_folder").await;
}

#[cfg(windows)]
#[tokio::test]
async fn conformance_ps_core_root_absent_never_created() {
    run_ps("core_root_absent_never_created").await;
}

#[cfg(windows)]
#[tokio::test]
async fn conformance_ps_core_key_outside_tag_types_refused() {
    run_ps("core_key_outside_tag_types_refused").await;
}

#[cfg(windows)]
#[tokio::test]
async fn conformance_ps_core_probe_checks_core_root() {
    run_ps("core_probe_checks_core_root").await;
}

#[cfg(windows)]
#[tokio::test]
async fn conformance_ps_core_restore_created_only_without_core_root() {
    run_ps("core_restore_created_only_without_core_root").await;
}

#[cfg(windows)]
#[tokio::test]
async fn conformance_ps_core_probe_refuses_unsafe_type_folder() {
    run_ps("core_probe_refuses_unsafe_type_folder").await;
}

#[cfg(windows)]
#[tokio::test]
async fn conformance_ps_core_probe_walks_every_folder_on_a_touched_path() {
    run_ps("core_probe_walks_every_folder_on_a_touched_path").await;
}

/// One byte of the staged script is changed after upload: the stub exits 97
/// before running anything, the call is `transport_failed` and the collection,
/// the journal and the snapshots are untouched (T-23-33).
#[cfg(windows)]
#[tokio::test]
async fn ps_stub_refuses_a_tampered_script_or_work_list() {
    for (file, tamper) in [("commit.ps1", 0usize), ("work.tsv", 1usize)] {
        let c = Ctx::ps();
        c.seed(FILE_B, b"live");
        let before = (c.listing(), tree_names(c.root()));
        let batch = c.batch(RUN, &[(FILE_A, br#"{"a":1}"#)], &[], None);
        let prepared = c
            .host
            .prepare(&batch.spec, &batch.tree)
            .await
            .expect("prepare");
        let path = c.staging_dir(RUN).join(file);
        let mut bytes = std::fs::read(&path).expect("the file was uploaded");
        let at = if tamper == 0 {
            bytes.len() / 2
        } else {
            bytes.iter().position(|b| *b == b'a').expect("a letter")
        };
        bytes[at] ^= 0x01;
        std::fs::write(&path, bytes).expect("tamper");
        let staged = tree_names(c.root());

        let err = c
            .host
            .commit(&prepared)
            .await
            .expect_err("a tampered file must not run");
        assert_eq!(err.code(), "transport_failed", "{file}: {err}");
        assert!(
            err.to_string().contains("does not match its hash"),
            "{file}: {err}"
        );
        assert_eq!(c.listing(), before.0, "{file}: the collection is untouched");
        assert!(c.journal().is_none(), "{file}: no journal was written");
        assert!(!c.snapshot_dir(RUN).exists(), "{file}: no snapshot");
        assert_eq!(tree_names(c.root()), staged, "{file}: nothing else changed");
    }
}

/// A target another process holds open without letting go of it. PowerShell
/// differs from `sh` here (C7b): a target held with `FILE_SHARE_READ` can be
/// read but not replaced, so the move fails after the bounded retries, the
/// commit names that entry's index at phase `writing`, and `restore` returns
/// the pre-run listing; a target held with no sharing at all cannot even be
/// hashed, which is a refusal (`held`) before the first move, not a stale plan
/// and not a partial write.
#[cfg(windows)]
#[tokio::test]
async fn ps_held_target_reports_index() {
    use std::os::windows::fs::OpenOptionsExt;
    const A: &str = "ignition/tag-provider/a/config.json";
    const B: &str = "ignition/tag-provider/b/config.json";
    let c = Ctx::ps();
    c.seed(A, b"old a");
    c.seed(B, b"old b");
    let before = c.listing();
    let batch = c.batch(RUN, &[(A, b"new a"), (B, b"new b")], &[], None);
    let prepared = c
        .host
        .prepare(&batch.spec, &batch.tree)
        .await
        .expect("prepare");
    let held = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1) // FILE_SHARE_READ
        .open(c.collection().join(B))
        .expect("hold the target");
    let report = c.host.commit(&prepared).await.expect("commit");
    assert_eq!(report.phase, JournalPhase::Writing, "{report:?}");
    assert_eq!(report.moved, vec![0], "{report:?}");
    let failure = report.failure.clone().expect("a failure");
    assert!(failure.contains("write 1"), "{failure}");
    assert!(
        !failure.contains("config.json"),
        "no path in the reason: {failure}"
    );
    assert_eq!(c.listing().get(A), Some(&sha256_hex(b"new a")));
    let record = c.record(RUN).expect("record");
    // the restore works while B is still held: B already is its pre-image
    let restored = c.host.restore(&record).await.expect("restore");
    drop(held);
    assert!(restored.failure.is_none(), "{restored:?}");
    assert_eq!(c.listing(), before, "restore returns the pre-run listing");

    // no sharing at all: refused before the first move
    std::fs::remove_file(c.deploy_dir().join("journal.json")).expect("drop the journal");
    let batch = c.batch(RUN2, &[(A, b"newer a"), (B, b"newer b")], &[], None);
    let prepared = c
        .host
        .prepare(&batch.spec, &batch.tree)
        .await
        .expect("prepare 2");
    let held = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(c.collection().join(B))
        .expect("hold the target exclusively");
    let err = c
        .host
        .commit(&prepared)
        .await
        .expect_err("an unreadable target is a refusal");
    drop(held);
    assert_eq!(err.code(), "transport_failed", "{err}");
    assert!(err.to_string().contains("holds it open"), "{err}");
    assert_eq!(c.listing(), before, "nothing moved");
    assert!(c.journal().is_none(), "no journal is left behind");
    assert!(!c.snapshot_dir(RUN2).exists());
}

/// A file moved in takes the collection's inherited access list (C7b: a moved
/// file otherwise keeps the protected list it had in the account home). Read
/// with `icacls`: every entry of the moved file is inherited from the directory
/// it was moved into. (A file made by this test process is no control: a
/// process in an ssh session gets explicit entries from its token's default
/// access list, which is not what the gateway's own files have.)
#[cfg(windows)]
#[tokio::test]
async fn ps_moved_file_has_only_inherited_entries() {
    let c = Ctx::ps();
    let batch = c.batch(RUN, &[(FILE_A, b"x")], &[], None);
    let report = c.apply(&batch).await;
    assert_eq!(report.phase, JournalPhase::Written, "{report:?}");
    let path = c.collection().join(FILE_A);
    let out = std::process::Command::new("icacls")
        .arg(&path)
        .output()
        .expect("icacls");
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let shown = path.display().to_string();
    let entries: Vec<&str> = text
        .lines()
        .map(|l| l.trim())
        .map(|l| l.strip_prefix(shown.as_str()).unwrap_or(l).trim())
        .filter(|l| l.contains(":("))
        .collect();
    assert!(!entries.is_empty(), "icacls listed no entry:\n{text}");
    assert!(
        entries.iter().all(|e| e.contains("(I)")),
        "an explicit entry on a moved file: {entries:?}"
    );
}

/// A staged copy that is a second name (a hard link) for the live file: the
/// script does not refuse it as `sh` does (it has no inode to compare), and the
/// move onto it must never lose the file (C7a-4).
#[cfg(windows)]
#[tokio::test]
async fn ps_self_move_through_a_hard_link_never_loses_the_file() {
    let c = Ctx::ps();
    c.seed(FILE_A, b"same bytes");
    let batch = c.batch(RUN, &[(FILE_A, b"same bytes")], &[], None);
    let prepared = c
        .host
        .prepare(&batch.spec, &batch.tree)
        .await
        .expect("prepare");
    let staged = c.staging_dir(RUN).join("files").join(FILE_A);
    std::fs::remove_file(&staged).expect("remove staged copy");
    std::fs::hard_link(c.collection().join(FILE_A), &staged).expect("hard link");
    let outcome = c.host.commit(&prepared).await;
    eprintln!("a staged hard link of the live file: {outcome:?}");
    assert_eq!(
        std::fs::read(c.collection().join(FILE_A)).expect("the file survives"),
        b"same bytes"
    );
}

/// A directory of the target path that became a junction after the plan was
/// made is not followed: the commit is `stale` and nothing is written through
/// the link.
#[cfg(windows)]
#[tokio::test]
async fn ps_junction_target_dir_is_refused() {
    let c = Ctx::ps();
    let batch = c.batch(RUN, &[(FILE_A, b"a")], &[], None);
    let prepared = c
        .host
        .prepare(&batch.spec, &batch.tree)
        .await
        .expect("prepare");
    let outside = tempfile::tempdir().expect("outside");
    let link = c.collection().join("ignition");
    make_junction(&link, outside.path());

    let report = c.host.commit(&prepared).await.expect("commit");
    assert!(report.stale, "{report:?}");
    assert!(report.moved.is_empty(), "{report:?}");
    assert!(c.journal().is_none() && !c.snapshot_dir(RUN).exists());
    assert_eq!(
        std::fs::read_dir(outside.path()).expect("outside").count(),
        0,
        "nothing was written through the link"
    );
    // remove the junction itself, never its target
    std::fs::remove_dir(&link).expect("drop the junction");
}

// ---- fault rows (local host only) ---------------------------------------------

const FILE_C: &str = "ignition/tag-provider/default/third.json";

/// Three writes, the middle one over an existing file, so a failure at index
/// 1 leaves the first moved and the second still the pre-run bytes.
fn three_writes(c: &Ctx) -> Batch {
    c.seed(FILE_B, b"old b");
    c.batch(
        RUN,
        &[(FILE_A, b"new a"), (FILE_B, b"new b"), (FILE_C, b"new c")],
        &[],
        None,
    )
}

/// A move that fails mid-commit is reported by index at phase `writing`; the
/// snapshot is complete, the journal says `writing`, and `restore` returns
/// the collection to the pre-run listing.
#[tokio::test]
async fn fail_move_at_leaves_a_recoverable_partial_tree() {
    let c = Ctx::local_faulty(ApplyFault::FailMoveAt(1));
    let batch = three_writes(&c);
    let before = c.listing();

    let report = c.apply(&batch).await;
    assert_eq!(report.phase, JournalPhase::Writing, "{report:?}");
    assert!(!report.stale, "{report:?}");
    assert_eq!(report.moved, vec![0], "only the first write moved");
    let failure = report.failure.clone().expect("a failure");
    assert!(failure.contains("write 1"), "{failure}");

    let after = c.listing();
    assert_eq!(after.get(FILE_A), Some(&sha256_hex(b"new a")));
    assert_eq!(after.get(FILE_B), Some(&sha256_hex(b"old b")), "not moved");
    assert_eq!(after.get(FILE_C), None, "never reached");
    assert_eq!(c.journal().expect("journal").phase, JournalPhase::Writing);
    assert_eq!(
        std::fs::read(c.snapshot_dir(RUN).join("files").join(FILE_B)).expect("pre-image"),
        b"old b",
        "the snapshot holds the pre-image"
    );

    let record = c.record(RUN).expect("record.json");
    let restored = c.host.restore(&record).await.expect("restore");
    assert!(restored.failure.is_none(), "{restored:?}");
    assert_eq!(c.listing(), before, "restore returns the pre-run listing");
}

/// A restore that fails is reported by index with the journal left at
/// `restoring`; a second restore on a clean host finishes the job.
#[tokio::test]
async fn fail_restore_at_reports_the_index() {
    let c = Ctx::local_faulty(ApplyFault::FailRestoreAt(1));
    let batch = three_writes(&c);
    let before = c.listing();
    let report = c.apply(&batch).await;
    assert_eq!(report.phase, JournalPhase::Written, "{report:?}");
    let record = c.record(RUN).expect("record.json");

    let failed = c.host.restore(&record).await.expect("restore");
    assert_eq!(failed.phase, JournalPhase::Restoring, "{failed:?}");
    let failure = failed.failure.clone().expect("a failure");
    assert!(failure.contains("restore 1"), "{failure}");
    assert_eq!(c.journal().expect("journal").phase, JournalPhase::Restoring);
    assert_ne!(c.listing(), before, "the restore stopped part way");

    let clean = c.clean_host();
    let restored = clean.restore(&record).await.expect("restore");
    assert!(restored.failure.is_none(), "{restored:?}");
    assert_eq!(c.listing(), before, "the second restore finishes the job");
}

/// A commit that hangs after its first move is an await point a test can
/// abort. What is left on disk is what a `kill -9` there leaves: the journal
/// at `writing`, one file moved, nothing else changed.
#[tokio::test]
async fn hang_after_move_can_be_aborted() {
    let c = Ctx::local();
    let batch = three_writes(&c);
    let before = c.listing();
    let notify = Arc::new(Notify::new());
    let host = Arc::new(
        c.clean_host()
            .with_apply_fault(ApplyFault::HangAfterMove(1, notify.clone())),
    );
    let prepared = host
        .prepare(&batch.spec, &batch.tree)
        .await
        .expect("prepare");
    let task = tokio::spawn({
        let host = host.clone();
        async move { host.commit(&prepared).await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(30), notify.notified())
        .await
        .expect("the commit reached the hang");
    task.abort();
    assert!(task.await.expect_err("aborted").is_cancelled());

    assert_eq!(c.journal().expect("journal").phase, JournalPhase::Writing);
    let after = c.listing();
    assert_eq!(after.get(FILE_A), Some(&sha256_hex(b"new a")), "one moved");
    assert_eq!(after.get(FILE_B), Some(&sha256_hex(b"old b")));
    assert_eq!(after.get(FILE_C), None);
    assert!(c.snapshot_dir(RUN).join("record.json").is_file());

    // Recovery from the aborted run is a restore.
    let record = c.record(RUN).expect("record.json");
    let restored = c.clean_host().restore(&record).await.expect("restore");
    assert!(restored.failure.is_none(), "{restored:?}");
    assert_eq!(c.listing(), before);
}

// ---- FaultyHost -------------------------------------------------------------

/// `FaultyHost` fails the named call on its nth invocation without calling the
/// inner host, delegates every other invocation, and records the calls.
#[tokio::test]
async fn faulty_host_fails_the_nth_call() {
    let c = Ctx::local();
    let host = FaultyHost::new(c.clean_host())
        .fail("restore", 1)
        .fail("finalize", 1)
        .fail("commit", 2);
    let batch = three_writes(&c);
    let before = c.listing();

    let prepared = host
        .prepare(&batch.spec, &batch.tree)
        .await
        .expect("prepare");
    let report = host.commit(&prepared).await.expect("first commit runs");
    assert_eq!(report.phase, JournalPhase::Written, "{report:?}");
    let written = c.listing();
    let record = c.record(RUN).expect("record");

    let err = host
        .restore(&record)
        .await
        .expect_err("the first restore fails");
    assert_eq!(err.code(), "transport_failed", "{err}");
    assert_eq!(c.listing(), written, "a failed call never reached the host");
    assert_eq!(c.journal().expect("journal").phase, JournalPhase::Written);

    let err = host
        .finalize(&record)
        .await
        .expect_err("the first finalize fails");
    assert_eq!(err.code(), "transport_failed", "{err}");
    assert!(c.journal().is_some(), "finalize did not run");

    let err = host
        .commit(&prepared)
        .await
        .expect_err("the second commit fails");
    assert_eq!(err.code(), "transport_failed", "{err}");

    let restored = host.restore(&record).await.expect("second restore runs");
    assert!(restored.failure.is_none(), "{restored:?}");
    assert_eq!(c.listing(), before);
    assert_eq!(
        host.calls(),
        vec![
            "prepare", "commit", "restore", "finalize", "commit", "restore"
        ]
    );
}

/// A hung call signals, never calls the inner host, and is an await point a
/// test can abort.
#[tokio::test]
async fn faulty_host_hangs_the_nth_call() {
    let c = Ctx::local();
    let notify = Arc::new(Notify::new());
    let host = FaultyHost::new(c.clean_host()).hang("finalize", 1, notify.clone());
    let batch = three_writes(&c);
    let prepared = host
        .prepare(&batch.spec, &batch.tree)
        .await
        .expect("prepare");
    host.commit(&prepared).await.expect("commit");
    let mut record = c.record(RUN).expect("record");
    record.state = RecordState::Applied;
    let post = record.post_map();
    record.post_fingerprint = Some(fingerprint(&post));

    let task = tokio::spawn({
        let host = host.clone();
        async move { host.finalize(&record).await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(20), notify.notified())
        .await
        .expect("finalize reached the hang");
    task.abort();
    assert!(task.await.expect_err("aborted").is_cancelled());

    assert!(c.journal().is_some(), "finalize never ran");
    assert!(c.staging_dir(RUN).is_dir());
    assert_eq!(host.calls(), vec!["prepare", "commit", "finalize"]);
}

/// A hook registered for a call's nth invocation runs after the inner call
/// returned and before the caller sees the result, once, and only for that
/// invocation.
#[tokio::test]
async fn faulty_host_runs_a_hook_after_the_nth_call() {
    let c = Ctx::local();
    let marker = c.root().join("hook-marker");
    let prepares = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let host = FaultyHost::new(c.clean_host())
        .after("commit", 1, {
            let marker = marker.clone();
            move || {
                let marker = marker.clone();
                async move {
                    tokio::fs::write(&marker, b"ran").await.expect("marker");
                }
            }
        })
        .after("prepare", 1, {
            let prepares = prepares.clone();
            move || {
                let prepares = prepares.clone();
                async move {
                    prepares.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            }
        });
    let batch = three_writes(&c);

    let prepared = host
        .prepare(&batch.spec, &batch.tree)
        .await
        .expect("prepare");
    assert_eq!(prepares.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(!marker.exists(), "the commit hook has not run yet");

    let report = host.commit(&prepared).await.expect("commit");
    assert!(marker.is_file(), "the hook ran before commit returned");
    assert_eq!(report.phase, JournalPhase::Written, "{report:?}");
    assert_eq!(
        report.moved,
        vec![0, 1, 2],
        "the result is the inner host's"
    );

    // A second prepare is invocation 2: the hook does not run again.
    host.prepare(&batch.spec, &batch.tree)
        .await
        .expect("second prepare");
    assert_eq!(prepares.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(host.calls(), vec!["prepare", "commit", "prepare"]);
}

/// Every row also runs against the POSIX script host on unix.
#[cfg(unix)]
#[test]
fn every_row_runs_against_the_sh_host() {
    let source = include_str!("deploy_host_conformance.rs");
    for row in scenarios() {
        let wired = format!("run_sh(\"{}\")", row.name);
        assert!(
            source.contains(&wired),
            "row {} is not run against the sh host",
            row.name
        );
    }
}

/// Every row also runs against the PowerShell script host on windows. The test
/// reads the source, so it checks the wiring on every platform and a row added
/// without a `conformance_ps_` test fails on the machine that adds it.
#[test]
fn every_row_runs_against_the_powershell_host() {
    let source = include_str!("deploy_host_conformance.rs");
    for row in scenarios() {
        let wired = format!("run_ps(\"{}\")", row.name);
        assert!(
            source.contains(&wired),
            "row {} is not run against the PowerShell host",
            row.name
        );
        let test = format!("async fn conformance_ps_{}()", row.name);
        assert!(source.contains(&test), "no test for {}", row.name);
    }
}

/// Every row has a test above, so adding a row without wiring it fails here.
#[test]
fn every_row_runs_against_the_local_host() {
    let source = include_str!("deploy_host_conformance.rs");
    for row in scenarios() {
        let wired = format!("run_local(\"{}\")", row.name);
        assert!(
            source.contains(&wired),
            "row {} is not run locally",
            row.name
        );
    }
}

// ---- the git host rows (plan 27-08) ------------------------------------------
//
// `GitHostRead` / `GitStateWriter` run the same rows through the local
// filesystem implementation and through the POSIX scripts of `SftpTransport`
// (the local `sftp-server` and `sh`), so the two answer identically for the
// same `.git`. 27-09 adds the Windows arm: a `SftpTransport` that believes it
// talks to a Windows host runs the Windows scripts (`winps::GIT_*`) under the
// local `pwsh`, with the parameters mapped from native Windows spellings to
// this machine's paths (`common::pwsh_exec::PwshRunner`). The rows print
// `PWSH-RAN <row>` or `PWSH-SKIPPED <row> (no pwsh)`.

#[cfg(unix)]
mod git_rows {
    use super::*;
    use common::git_fixture::{BRANCH, GATEWAY, GitFixture, PROJECT};
    use ignition_core::deploy::git_advance::{GitWrite, GitWriteName, OldValue};
    use ignition_core::deploy::git_state::GitFiles;
    use ignition_core::deploy::transport::projects::{
        GIT_CHANGED_OPERATION, GitEntry, GitHostRead, GitStateWriter, ImportDir,
    };
    use ignition_core::error::CoreError;

    const RUN: &str = "20261114T101500Z-ab12";

    /// Runs the real processes, with the `stat` shim for a BSD host (the
    /// Phase 25 probe is a GNU `stat -c %F` script).
    struct ShimRunner;

    #[async_trait::async_trait]
    impl ignition_core::deploy::transport::process::ProcessRunner for ShimRunner {
        async fn run(
            &self,
            program: &std::ffi::OsStr,
            args: &[std::ffi::OsString],
            stdin: Option<Vec<u8>>,
            timeout: std::time::Duration,
        ) -> ignition_core::deploy::transport::process::ProcessOutput {
            let (program, args) = common::posix_exec::shimmed(program, args);
            TokioProcessRunner
                .run(&program, &args, stdin, timeout)
                .await
        }
    }

    /// A fixture `.git` and the pair of traits under test.
    pub struct GitCtx {
        pub fx: GitFixture,
        pub read: Box<dyn GitHostRead>,
        pub write: Box<dyn GitStateWriter>,
        /// The directory `ign-deploy/` lands in: the data dir for the local
        /// implementation, the account home for the POSIX one.
        pub ledger: PathBuf,
        _home: Option<tempfile::TempDir>,
    }

    impl GitCtx {
        pub fn local() -> GitCtx {
            let fx = GitFixture::new();
            let ledger = fx.data_dir.clone();
            GitCtx {
                read: Box::new(LocalFsTransport::new(fx.data_dir.clone(), "nodes.local")),
                write: Box::new(LocalFsTransport::new(fx.data_dir.clone(), "nodes.local")),
                ledger,
                _home: None,
                fx,
            }
        }

        pub fn posix() -> GitCtx {
            let fx = GitFixture::new();
            let home = tempfile::tempdir().expect("home");
            let build = || {
                let shell = RemoteShell::local_sftp_server(
                    &common::sftp_server::sftp_server_path(),
                    Arc::new(ShimRunner),
                    std::time::Duration::from_secs(120),
                )
                .local_exec();
                let data = posix_root(&fx.data_dir.display().to_string()).expect("posix root");
                let home_root = posix_root(&home.path().display().to_string()).expect("home");
                SftpTransport::new(shell, data, "nodes.sh").with_home(&home_root)
            };
            GitCtx {
                read: Box::new(build()),
                write: Box::new(build()),
                ledger: home.path().to_path_buf(),
                _home: Some(home),
                fx,
            }
        }

        /// The Windows arm: the Windows scripts under the local `pwsh`.
        pub fn pwsh() -> GitCtx {
            let fx = GitFixture::new();
            let home = tempfile::tempdir().expect("home");
            let build = || {
                // the account home is spelled as a Windows host spells it
                // (a read stages its archive there and refuses any other
                // spelling); the runner maps it to the real directory
                let runner = common::pwsh_exec::PwshHomeRunner {
                    home: home.path().to_path_buf(),
                };
                let shell = RemoteShell::local_sftp_server(
                    &common::sftp_server::sftp_server_path(),
                    Arc::new(runner),
                    std::time::Duration::from_secs(120),
                )
                .local_exec();
                let data = posix_root(&fx.data_dir.display().to_string()).expect("posix root");
                SftpTransport::new_windows(shell, data, "nodes.pwsh")
                    .with_home(common::pwsh_exec::SEAM_HOME)
            };
            GitCtx {
                read: Box::new(build()),
                write: Box::new(build()),
                ledger: home.path().to_path_buf(),
                _home: Some(home),
                fx,
            }
        }

        /// The local-filesystem implementation over the same `.git`: the
        /// reference every host's answer is compared with.
        pub fn reference(&self) -> LocalFsTransport {
            LocalFsTransport::new(self.fx.data_dir.clone(), "nodes.reference")
        }

        pub fn save_repo(&self) -> PathBuf {
            self.ledger
                .join("ign-deploy")
                .join(GATEWAY)
                .join("projects")
                .join(PROJECT)
                .join("git-save")
                .join(RUN)
                .join("repo")
        }
    }

    fn is_transport_failed(err: &CoreError) -> bool {
        matches!(err, CoreError::TransportFailed { .. })
    }

    /// Whether this process ignores mode bits (root).
    fn ignores_modes(dir: &Path) -> bool {
        use std::os::unix::fs::PermissionsExt;
        let probe = dir.join(".mode-probe");
        std::fs::create_dir_all(&probe).expect("probe dir");
        std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o000)).expect("chmod");
        let ignored = std::fs::read_dir(&probe).is_ok();
        std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        std::fs::remove_dir(&probe).expect("rm probe");
        ignored
    }

    pub async fn git_state_reads_same(c: &GitCtx) {
        std::fs::write(c.fx.git_dir().join("index.lock"), "").expect("lock");
        c.fx.git_in_project(&["branch", "feature/x"]);
        let want: GitFiles = c
            .reference()
            .read_git_state(PROJECT)
            .await
            .expect("reference");
        let got = c.read.read_git_state(PROJECT).await.expect("host");
        assert_eq!(got, want);
        assert_eq!(got.kind, GitEntry::Directory);
        assert!(got.markers.contains(&"index.lock".to_string()));
        // an entry that is not a directory is answered by kind
        std::fs::remove_dir_all(c.fx.git_dir()).expect("rm");
        let absent = c.read.read_git_state(PROJECT).await.expect("absent");
        assert_eq!(absent, GitFiles::without_contents(GitEntry::Absent));
    }

    pub async fn git_save_restore_round_trip(c: &GitCtx) {
        let reference = c
            .reference()
            .git_manifest(PROJECT)
            .await
            .expect("reference");
        assert_eq!(
            c.read.git_manifest(PROJECT).await.expect("manifest"),
            reference,
            "every implementation digests a .git alike"
        );
        let saved = c.write.save_git(GATEWAY, PROJECT, RUN).await.expect("save");
        assert_eq!(saved, reference);
        assert_eq!(
            c.read
                .save_manifest(GATEWAY, PROJECT, RUN)
                .await
                .expect("save manifest"),
            reference
        );
        assert!(c.save_repo().is_dir(), "{}", c.save_repo().display());
        // a second save of the same run is refused
        let err = c
            .write
            .save_git(GATEWAY, PROJECT, RUN)
            .await
            .expect_err("again");
        assert!(is_transport_failed(&err), "{err:?}");

        std::fs::remove_dir_all(c.fx.git_dir()).expect("rm .git");
        let back = c
            .write
            .restore_git(GATEWAY, PROJECT, RUN)
            .await
            .expect("restore");
        assert_eq!(back, reference);
        assert_eq!(c.read.git_manifest(PROJECT).await.expect("live"), reference);

        c.write
            .remove_git_save(GATEWAY, PROJECT, RUN)
            .await
            .expect("remove");
        assert!(!c.save_repo().exists());
        c.write
            .remove_git_save(GATEWAY, PROJECT, RUN)
            .await
            .expect("absent is fine");
    }

    pub async fn git_restore_refuses_present(c: &GitCtx) {
        c.write.save_git(GATEWAY, PROJECT, RUN).await.expect("save");
        let before = c.read.git_manifest(PROJECT).await.expect("manifest");
        let err = c
            .write
            .restore_git(GATEWAY, PROJECT, RUN)
            .await
            .expect_err("present");
        assert!(is_transport_failed(&err), "{err:?}");
        assert!(err.to_string().contains("never replaced"), "{err}");
        // a symlink where `.git` would go counts as present too
        assert_eq!(
            c.read.git_manifest(PROJECT).await.expect("untouched"),
            before
        );
        std::fs::remove_dir_all(c.fx.git_dir()).expect("rm");
        std::os::unix::fs::symlink("/", c.fx.git_dir()).expect("symlink");
        let err = c
            .write
            .restore_git(GATEWAY, PROJECT, RUN)
            .await
            .expect_err("symlink");
        assert!(is_transport_failed(&err), "{err:?}");
        std::fs::remove_file(c.fx.git_dir()).expect("rm link");
        c.write
            .restore_git(GATEWAY, PROJECT, RUN)
            .await
            .expect("restore when absent");
    }

    /// 27-31: a write leaves no `git-stage-*` behind in the ledger root, on
    /// any host (a host that has no such stage has none to leave).
    fn assert_no_git_stage(c: &GitCtx, after: &str) {
        let root = c.ledger.join("ign-deploy");
        let left: Vec<String> = match std::fs::read_dir(&root) {
            Ok(entries) => entries
                .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
                .filter(|name| name.starts_with("git-stage-"))
                .collect(),
            Err(_) => Vec::new(),
        };
        assert!(left.is_empty(), "{after} left a stage behind: {left:?}");
    }

    /// CodeRabbit #56 round 2: a lock another writer holds that carries
    /// exactly the bytes this write would put there is still that writer's.
    /// The write is refused at that lock, and neither the refusal nor any
    /// cleanup after it removes the lock (on Windows the cleanup used to match
    /// locks by length and SHA-256).
    pub async fn git_write_keeps_an_equal_byte_foreign_lock(c: &GitCtx) {
        let head = std::fs::read(c.fx.git_dir().join("HEAD")).expect("head");
        let bytes = b"ref: refs/heads/other\n".to_vec();
        let foreign = c.fx.git_dir().join("HEAD.lock");
        std::fs::write(&foreign, &bytes).expect("foreign lock");
        let writes = vec![
            GitWrite {
                old: Default::default(),
                packed_refs_old: None,
                name: GitWriteName::Config,
                bytes: b"[core]\n".to_vec(),
            },
            GitWrite {
                old: Default::default(),
                packed_refs_old: None,
                name: GitWriteName::Head,
                bytes: bytes.clone(),
            },
        ];
        let err = c
            .write
            .write_git_files(PROJECT, &writes)
            .await
            .expect_err("HEAD.lock is held");
        assert!(is_transport_failed(&err), "{err:?}");
        assert_eq!(
            std::fs::read(&foreign).expect("the foreign lock is still there"),
            bytes
        );
        assert!(
            !c.fx.git_dir().join("config.lock").exists(),
            "no lock of ours is left"
        );
        assert_eq!(
            std::fs::read(c.fx.git_dir().join("HEAD")).expect("head"),
            head
        );
        assert_no_git_stage(c, "a refused write");
        std::fs::remove_file(&foreign).expect("rm lock");
    }

    pub async fn git_write_lock_refuses(c: &GitCtx) {
        let head = std::fs::read(c.fx.git_dir().join("HEAD")).expect("head");
        std::fs::write(c.fx.git_dir().join("config.lock"), "held").expect("lock");
        let writes = vec![
            GitWrite {
                old: Default::default(),
                packed_refs_old: None,
                name: GitWriteName::Head,
                bytes: b"ref: refs/heads/other\n".to_vec(),
            },
            GitWrite {
                old: Default::default(),
                packed_refs_old: None,
                name: GitWriteName::Config,
                bytes: b"[core]\n".to_vec(),
            },
        ];
        let err = c
            .write
            .write_git_files(PROJECT, &writes)
            .await
            .expect_err("held");
        assert!(is_transport_failed(&err), "{err:?}");
        assert!(err.to_string().contains("config"), "{err}");
        assert_eq!(
            std::fs::read(c.fx.git_dir().join("HEAD")).expect("head"),
            head
        );
        assert_no_git_stage(c, "a refused write");
        std::fs::remove_file(c.fx.git_dir().join("config.lock")).expect("rm lock");
        // with the lock gone the same write lands, and reads back equal
        c.write
            .write_git_files(PROJECT, &writes)
            .await
            .expect("write");
        assert_no_git_stage(c, "a write that landed");
        for write in &writes {
            assert_eq!(
                std::fs::read(c.fx.git_dir().join(write.name.rel())).expect("file"),
                write.bytes
            );
            let digest = c
                .read
                .git_file_digest(PROJECT, &write.name)
                .await
                .expect("digest");
            assert_eq!(digest, Some(sha256_hex(&write.bytes)));
        }
    }

    /// 27-45 (F4): a write whose target is no longer what the run read is
    /// refused with the shared marker; the changed ref keeps its new value,
    /// no lock of ours is left, and the writes before it stay. With the old
    /// value brought up to date the same write lands. All three hosts: the pwsh
    /// host compares since 27-52 (`winps::GIT_REPLACE`).
    pub async fn git_write_refuses_a_changed_target(c: &GitCtx) {
        let branch = GitWriteName::BranchRef(BRANCH.to_string());
        let rel = branch.rel();
        let read_at_plan = std::fs::read(c.fx.git_dir().join(&rel)).expect("branch ref");
        let head = std::fs::read(c.fx.git_dir().join("HEAD")).expect("head");
        let writes_for = |branch_old: &[u8]| {
            vec![
                GitWrite {
                    name: GitWriteName::Head,
                    bytes: head.clone(),
                    old: OldValue::Sha256(sha256_hex(&head)),
                    packed_refs_old: None,
                },
                GitWrite {
                    name: branch.clone(),
                    bytes: b"1111111111111111111111111111111111111111\n".to_vec(),
                    old: OldValue::Sha256(sha256_hex(branch_old)),
                    packed_refs_old: None,
                },
            ]
        };
        // the Designer commits after the run read the repository
        let designer = b"2222222222222222222222222222222222222222\n".to_vec();
        std::fs::write(c.fx.git_dir().join(&rel), &designer).expect("designer commit");
        let err = c
            .write
            .write_git_files(PROJECT, &writes_for(&read_at_plan))
            .await
            .expect_err("a changed ref is refused");
        match &err {
            CoreError::TransportFailed {
                operation, detail, ..
            } => {
                assert_eq!(operation, GIT_CHANGED_OPERATION, "{err:?}");
                assert!(detail.contains(&rel), "names the file: {detail}");
            }
            other => panic!("not a transport failure: {other:?}"),
        }
        assert_eq!(
            std::fs::read(c.fx.git_dir().join(&rel)).expect("ref"),
            designer,
            "the Designer's value stays"
        );
        assert!(
            !c.fx.git_dir().join(format!("{rel}.lock")).exists(),
            "no lock of ours is left"
        );
        assert_no_git_stage(c, "a refused write");
        // brought up to date, the same write lands
        c.write
            .write_git_files(PROJECT, &writes_for(&designer))
            .await
            .expect("an unchanged target is written");
        assert_eq!(
            std::fs::read(c.fx.git_dir().join(&rel)).expect("ref"),
            b"1111111111111111111111111111111111111111\n"
        );
    }

    pub async fn git_probe_denied_names_path(c: &GitCtx) {
        use std::os::unix::fs::PermissionsExt;
        c.write.probe_write(PROJECT, RUN).await.expect("probe");
        let probe = format!(".ign-probe-{RUN}");
        assert!(!c.fx.project_dir().join(&probe).exists());
        assert!(!c.fx.git_dir().join(&probe).exists());
        if ignores_modes(&c.fx.data_dir) {
            return;
        }
        std::fs::set_permissions(c.fx.project_dir(), std::fs::Permissions::from_mode(0o555))
            .expect("chmod");
        let err = c
            .write
            .probe_write(PROJECT, RUN)
            .await
            .expect_err("project");
        std::fs::set_permissions(c.fx.project_dir(), std::fs::Permissions::from_mode(0o755))
            .expect("chmod");
        assert!(is_transport_failed(&err), "{err:?}");
        assert!(err.to_string().contains("projects/CapApp"), "{err}");
        assert!(!err.to_string().contains("projects/CapApp/.git"), "{err}");
        std::fs::set_permissions(c.fx.git_dir(), std::fs::Permissions::from_mode(0o555))
            .expect("chmod");
        let err = c.write.probe_write(PROJECT, RUN).await.expect_err("git");
        std::fs::set_permissions(c.fx.git_dir(), std::fs::Permissions::from_mode(0o755))
            .expect("chmod");
        assert!(is_transport_failed(&err), "{err:?}");
        assert!(err.to_string().contains("projects/CapApp/.git"), "{err}");
    }

    pub async fn git_save_rm_refuses_foreign_path(c: &GitCtx) {
        c.write.save_git(GATEWAY, PROJECT, RUN).await.expect("save");
        // a run id that is a path never builds one
        for run in ["../x", "a/b", "", "a\nb"] {
            let err = c
                .write
                .remove_git_save(GATEWAY, PROJECT, run)
                .await
                .expect_err(run);
            assert!(
                matches!(
                    err,
                    CoreError::TransportFailed { .. } | CoreError::DeployRunInvalid { .. }
                ),
                "{run:?}: {err:?}"
            );
        }
        // a symlink on the way is never followed: the target keeps its files
        let save_dir = c
            .ledger
            .join("ign-deploy")
            .join(GATEWAY)
            .join("projects")
            .join(PROJECT);
        let elsewhere = c.fx.data_dir.join("elsewhere-keep");
        std::fs::create_dir_all(elsewhere.join(RUN).join("repo")).expect("keep");
        std::fs::write(elsewhere.join(RUN).join("repo").join("precious"), "x").expect("file");
        std::fs::rename(save_dir.join("git-save"), save_dir.join("git-save.real")).expect("rename");
        std::os::unix::fs::symlink(&elsewhere, save_dir.join("git-save")).expect("link");
        let err = c
            .write
            .remove_git_save(GATEWAY, PROJECT, RUN)
            .await
            .expect_err("link");
        assert!(is_transport_failed(&err), "{err:?}");
        assert!(elsewhere.join(RUN).join("repo").join("precious").is_file());
        assert!(
            save_dir
                .join("git-save.real")
                .join(RUN)
                .join("repo")
                .is_dir()
        );
    }

    /// 27-30 (CR-B1): a gateway or a project named `repo` must not turn the
    /// removal of one run's save into the removal of the ledger. Every host
    /// removes only `git-save/<run>/repo`; the release record, the journals
    /// and another run's save stay, byte for byte.
    pub async fn git_save_rm_named_repo(c: &GitCtx) {
        const OTHER: &str = "20261114T101600Z-cd34";
        for (gateway, project) in [("repo", "p1"), ("gw1", "repo"), ("repo", "repo")] {
            let proj = c
                .ledger
                .join("ign-deploy")
                .join(gateway)
                .join("projects")
                .join(project);
            let save = |run: &str| proj.join("git-save").join(run).join("repo");
            for run in [RUN, OTHER] {
                std::fs::create_dir_all(save(run).join("objects")).expect("save");
                std::fs::write(save(run).join("HEAD"), format!("ref: {run}\n")).expect("head");
                std::fs::write(save(run).join("objects").join("o1"), run).expect("object");
            }
            std::fs::create_dir_all(proj.join("release")).expect("release");
            std::fs::write(proj.join("release").join("release.json"), "{\"keep\":1}")
                .expect("record");
            std::fs::create_dir_all(proj.join("journals")).expect("journals");
            std::fs::write(proj.join("journals").join("j1.json"), "journal").expect("journal");

            let label = format!("{gateway}/{project}");
            c.write
                .remove_git_save(gateway, project, RUN)
                .await
                .unwrap_or_else(|e| panic!("{label}: {e:?}"));
            assert!(
                !proj.join("git-save").join(RUN).exists(),
                "{label}: removed"
            );
            assert_eq!(
                std::fs::read_to_string(proj.join("release").join("release.json")).expect("record"),
                "{\"keep\":1}",
                "{label}: the release record survives"
            );
            assert_eq!(
                std::fs::read_to_string(proj.join("journals").join("j1.json")).expect("journal"),
                "journal",
                "{label}: the journals survive"
            );
            assert_eq!(
                std::fs::read_to_string(save(OTHER).join("objects").join("o1")).expect("other"),
                OTHER,
                "{label}: another run's save survives"
            );
            assert_eq!(
                std::fs::read_to_string(save(OTHER).join("HEAD")).expect("other head"),
                format!("ref: {OTHER}\n"),
                "{label}"
            );
            // a second removal finds nothing and is fine
            c.write
                .remove_git_save(gateway, project, RUN)
                .await
                .unwrap_or_else(|e| panic!("{label} again: {e:?}"));
        }
    }

    pub async fn git_size_matches_manifest(c: &GitCtx) {
        let manifest = c.read.git_manifest(PROJECT).await.expect("manifest");
        let size = c.read.git_size(PROJECT).await.expect("size");
        assert_eq!(size.files, manifest.files);
        assert_eq!(size.bytes, manifest.bytes);
        let free = c.read.free_bytes(GATEWAY, PROJECT).await.expect("free");
        assert!(free > 0);
        // a symlink inside refuses
        std::os::unix::fs::symlink("/", c.fx.git_dir().join("l")).expect("symlink");
        let err = c.read.git_size(PROJECT).await.expect_err("symlink");
        assert!(is_transport_failed(&err), "{err:?}");
        std::fs::remove_file(c.fx.git_dir().join("l")).expect("rm");
        // `git.yaml`: absent is None, present reads back, a symlink refuses
        assert_eq!(c.read.read_git_yaml().await.expect("absent"), None);
        std::fs::write(c.fx.data_dir.join("git.yaml"), "a: 1\n").expect("yaml");
        assert_eq!(
            c.read.read_git_yaml().await.expect("present"),
            Some(b"a: 1\n".to_vec())
        );
        let yaml = c.fx.data_dir.join("git.yaml");
        std::fs::rename(&yaml, c.fx.data_dir.join("real.yaml")).expect("rename");
        std::os::unix::fs::symlink("real.yaml", &yaml).expect("symlink");
        let err = c.read.read_git_yaml().await.expect_err("symlink");
        assert_eq!(err.code(), "deploy_run_invalid", "{err}");
        // the module's import directories (27-18): a directory, absent, and a
        // symlink that is reported and never followed
        let project = c.fx.project_dir();
        assert_eq!(
            c.read
                .project_dir_entry(PROJECT, ImportDir::Tags)
                .await
                .expect("tags"),
            GitEntry::Directory
        );
        assert_eq!(
            c.read
                .project_dir_entry(PROJECT, ImportDir::Themes)
                .await
                .expect("themes"),
            GitEntry::Absent
        );
        std::os::unix::fs::symlink("/", project.join("themes")).expect("symlink");
        assert_eq!(
            c.read
                .project_dir_entry(PROJECT, ImportDir::Themes)
                .await
                .expect("themes link"),
            GitEntry::Symlink
        );
        std::fs::remove_file(project.join("themes")).expect("rm");
        // `project.json` (27-37): a regular file, absent, a directory and a
        // link, each by name, nothing followed
        let manifest = project.join("project.json");
        assert_eq!(
            c.read
                .project_dir_entry(PROJECT, ImportDir::ProjectJson)
                .await
                .expect("project.json"),
            GitEntry::File
        );
        let kept = std::fs::read(&manifest).expect("project.json");
        std::fs::remove_file(&manifest).expect("rm");
        assert_eq!(
            c.read
                .project_dir_entry(PROJECT, ImportDir::ProjectJson)
                .await
                .expect("project.json"),
            GitEntry::Absent
        );
        std::fs::create_dir(&manifest).expect("mkdir");
        assert_eq!(
            c.read
                .project_dir_entry(PROJECT, ImportDir::ProjectJson)
                .await
                .expect("project.json"),
            GitEntry::Directory
        );
        std::fs::remove_dir(&manifest).expect("rmdir");
        std::os::unix::fs::symlink("/", &manifest).expect("symlink");
        assert_eq!(
            c.read
                .project_dir_entry(PROJECT, ImportDir::ProjectJson)
                .await
                .expect("project.json"),
            GitEntry::Symlink
        );
        std::fs::remove_file(&manifest).expect("rm");
        std::fs::write(&manifest, kept).expect("put back");
        assert_eq!(
            c.read
                .project_dir_entry("NoSuchProject", ImportDir::Tags)
                .await
                .expect("no project"),
            GitEntry::Absent
        );
        let err = c
            .read
            .project_dir_entry("../escape", ImportDir::Tags)
            .await
            .expect_err("a name that is not one component");
        assert!(is_transport_failed(&err), "{err:?}");
    }

    /// Every file a listing names, as a fetch takes them.
    fn objects_files(
        list: &ignition_core::deploy::git_objects::GitObjectList,
    ) -> Vec<ignition_core::deploy::git_objects::GitObjectFile> {
        use ignition_core::deploy::git_objects::GitObjectFile;
        let mut files = list.loose.clone();
        for pack in &list.packs {
            for (rel, size) in [
                (pack.idx_rel(), pack.idx_size),
                (pack.pack_rel(), pack.pack_size),
            ] {
                files.push(GitObjectFile { rel, size });
            }
        }
        files
    }

    /// The files below `dir`, as `/`-separated paths, sorted.
    fn objects_below(dir: &Path) -> Vec<String> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(current) = stack.pop() {
            for entry in std::fs::read_dir(&current).expect("ls") {
                let path = entry.expect("entry").path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    out.push(
                        path.strip_prefix(dir)
                            .expect("below")
                            .to_string_lossy()
                            .into_owned(),
                    );
                }
            }
        }
        out.sort();
        out
    }

    /// No staging directory of a read is left in `home`.
    fn no_staging_left(home: &Path) {
        let left: Vec<String> = std::fs::read_dir(home)
            .expect("home")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".ign-ctl"))
            .collect();
        assert!(left.is_empty(), "staging left behind: {left:?}");
    }

    /// 27-11: every host lists the object files of the same repo identically
    /// (loose objects with packs), and refuses what a read must not trust: a
    /// symlink anywhere in the two levels, a missing `objects` directory.
    pub async fn git_objects_list_same(c: &GitCtx) {
        c.fx.gateway_gc();
        c.fx.designer_commit(false);
        let want = c
            .reference()
            .list_git_objects(PROJECT)
            .await
            .expect("reference");
        assert!(!want.loose.is_empty() && !want.packs.is_empty(), "{want:?}");
        assert_eq!(c.read.list_git_objects(PROJECT).await.expect("host"), want);

        // a symlink refuses the whole listing, on a fan-out directory or in it
        let objects = c.fx.git_dir().join("objects");
        for link in [objects.join("zz"), objects.join("pack/link")] {
            std::os::unix::fs::symlink("/", &link).expect("symlink");
            let err = c.read.list_git_objects(PROJECT).await.expect_err("symlink");
            assert!(is_transport_failed(&err), "{err:?}");
            std::fs::remove_file(&link).expect("rm");
        }
        assert_eq!(c.read.list_git_objects(PROJECT).await.expect("host"), want);

        // names of no fixed shape are ignored, never listed
        std::fs::write(objects.join("pack/pack-extra.keep"), "").expect("keep");
        std::fs::write(objects.join("info/packs"), "x\n").expect("packs");
        assert_eq!(c.read.list_git_objects(PROJECT).await.expect("host"), want);

        // an absent repo, or one with no `objects`, is an error and never empty
        std::fs::rename(&objects, c.fx.git_dir().join("objects-away")).expect("move");
        let err = c
            .read
            .list_git_objects(PROJECT)
            .await
            .expect_err("no objects");
        assert!(is_transport_failed(&err), "{err:?}");
        std::fs::rename(c.fx.git_dir().join("objects-away"), &objects).expect("back");
        let err = c
            .read
            .list_git_objects("Nope")
            .await
            .expect_err("no project");
        assert!(is_transport_failed(&err), "{err:?}");
    }

    /// 27-11: the fetch is a byte-identical round trip of exactly the listed
    /// files on every host, never overwrites a file already in the
    /// destination, and leaves no staging directory behind.
    pub async fn git_objects_fetch_round_trip(c: &GitCtx) {
        c.fx.gateway_gc();
        c.fx.designer_commit(false);
        let list = c.read.list_git_objects(PROJECT).await.expect("list");
        let files = objects_files(&list);
        assert!(files.len() > 3, "{}", files.len());
        let dest = tempfile::tempdir().expect("dest");
        c.read
            .fetch_git_objects(PROJECT, &files, dest.path())
            .await
            .expect("fetch");
        let mut want: Vec<String> = files.iter().map(|f| f.rel.clone()).collect();
        want.sort();
        assert_eq!(objects_below(dest.path()), want, "exactly the listed files");
        for file in &files {
            assert_eq!(
                std::fs::read(dest.path().join(&file.rel)).expect("copy"),
                std::fs::read(c.fx.git_dir().join(&file.rel)).expect("source"),
                "{}",
                file.rel
            );
        }
        no_staging_left(&c.ledger);

        // a second fetch into the same destination refuses: nothing is
        // overwritten, and a copy that was not there before is not made
        let first = files[0].clone();
        let target = dest.path().join(&first.rel);
        std::fs::write(&target, "mine").expect("mine");
        let err = c
            .read
            .fetch_git_objects(PROJECT, std::slice::from_ref(&first), dest.path())
            .await
            .expect_err("exists");
        assert!(is_transport_failed(&err), "{err:?}");
        assert_eq!(std::fs::read(&target).expect("kept"), b"mine");
        no_staging_left(&c.ledger);

        // an empty request is a success that copies nothing
        let empty = tempfile::tempdir().expect("empty");
        c.read
            .fetch_git_objects(PROJECT, &[], empty.path())
            .await
            .expect("nothing");
        assert!(objects_below(empty.path()).is_empty());
    }

    /// 27-11: a name outside the fixed shapes, a size that is not the listed
    /// size and a file that has gone refuse on every host, and nothing is
    /// installed.
    pub async fn git_objects_refuse_bad_name(c: &GitCtx) {
        use ignition_core::deploy::git_objects::GitObjectFile;
        let list = c.read.list_git_objects(PROJECT).await.expect("list");
        let good = list.loose[0].clone();
        let dest = tempfile::tempdir().expect("dest");
        for rel in [
            "config",
            "hooks/pre-commit",
            "info/exclude",
            "objects/info/alternates",
            "objects/../config",
            "objects/pack/pack-xyz.pack",
            "objects/ab/cd:ef",
            "/etc/passwd",
            "",
        ] {
            let bad = GitObjectFile {
                rel: rel.to_string(),
                size: 1,
            };
            c.read
                .fetch_git_objects(PROJECT, &[good.clone(), bad], dest.path())
                .await
                .expect_err(rel);
            assert!(objects_below(dest.path()).is_empty(), "{rel:?} installed");
        }
        // a size that is not the listed size
        let wrong = GitObjectFile {
            rel: good.rel.clone(),
            size: good.size + 1,
        };
        assert!(
            c.read
                .fetch_git_objects(PROJECT, &[wrong], dest.path())
                .await
                .is_err()
        );
        assert!(objects_below(dest.path()).is_empty());
        // a file that went away after the listing
        std::fs::remove_file(c.fx.git_dir().join(&good.rel)).expect("rm");
        assert!(
            c.read
                .fetch_git_objects(PROJECT, std::slice::from_ref(&good), dest.path())
                .await
                .is_err()
        );
        assert!(objects_below(dest.path()).is_empty());
        no_staging_left(&c.ledger);
    }

    /// 27-41: every host reads the same disk of a project after an import:
    /// size and sha256 of every file below the project directory but the `.git`
    /// subtree, for names with spaces and a leading dash and for an empty file;
    /// a link anywhere refuses on every host (one in `.git` is not looked at),
    /// and so does a project that is missing.
    pub async fn project_file_digests_same(c: &GitCtx) {
        let project = c.fx.project_dir();
        for (rel, body) in [
            ("ignition/script-python/with space/plain.py", "body\n"),
            ("ignition/script-python/-dash/-x.py", "dash\n"),
            ("ignition/script-python/empty.py", ""),
        ] {
            let path = project.join(rel);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
            std::fs::write(&path, body).expect("file");
        }
        std::os::unix::fs::symlink("HEAD", c.fx.git_dir().join("a-link")).expect("link in .git");
        let want = c
            .reference()
            .project_file_digests(PROJECT)
            .await
            .expect("reference");
        assert!(want.len() > 10, "{want:?}");
        assert!(want.contains_key("project.json"));
        assert!(
            want.keys().all(|name| !name.starts_with(".git")),
            "{want:?}"
        );
        assert!(want.values().any(|file| file.size == 0), "an empty file");
        assert_eq!(
            c.read.project_file_digests(PROJECT).await.expect("host"),
            want
        );

        let planted = project.join("ignition/script-python/planted");
        std::os::unix::fs::symlink("project.json", &planted).expect("link");
        for host in [&c.reference() as &dyn GitHostRead, c.read.as_ref()] {
            let err = host
                .project_file_digests(PROJECT)
                .await
                .expect_err("a link below the project");
            assert!(is_transport_failed(&err), "{err:?}");
        }
        std::fs::remove_file(&planted).expect("rm link");
        assert_eq!(
            c.read.project_file_digests(PROJECT).await.expect("host"),
            want
        );
        let err = c
            .read
            .project_file_digests("Nope")
            .await
            .expect_err("no project");
        assert!(is_transport_failed(&err), "{err:?}");
    }

    macro_rules! git_row_tests {
        ($($name:ident, $ctor:path, $row:ident;)*) => {
            $(
                #[tokio::test]
                async fn $name() {
                    let ctx = $ctor();
                    $row(&ctx).await;
                }
            )*
        };
    }

    git_row_tests! {
        conformance_git_local_git_state_reads_same, GitCtx::local, git_state_reads_same;
        conformance_git_local_git_save_restore_round_trip, GitCtx::local, git_save_restore_round_trip;
        conformance_git_local_git_restore_refuses_present, GitCtx::local, git_restore_refuses_present;
        conformance_git_local_git_write_lock_refuses, GitCtx::local, git_write_lock_refuses;
        conformance_git_local_git_write_keeps_an_equal_byte_foreign_lock, GitCtx::local, git_write_keeps_an_equal_byte_foreign_lock;
        conformance_git_local_git_probe_denied_names_path, GitCtx::local, git_probe_denied_names_path;
        conformance_git_local_git_save_rm_refuses_foreign_path, GitCtx::local, git_save_rm_refuses_foreign_path;
        conformance_git_local_git_save_rm_named_repo, GitCtx::local, git_save_rm_named_repo;
        conformance_git_local_git_size_matches_manifest, GitCtx::local, git_size_matches_manifest;
        conformance_git_local_git_objects_list_same, GitCtx::local, git_objects_list_same;
        conformance_git_local_git_objects_fetch_round_trip, GitCtx::local, git_objects_fetch_round_trip;
        conformance_git_local_git_objects_refuse_bad_name, GitCtx::local, git_objects_refuse_bad_name;
        conformance_git_local_project_file_digests_same, GitCtx::local, project_file_digests_same;
        conformance_git_local_git_write_refuses_a_changed_target, GitCtx::local, git_write_refuses_a_changed_target;
    }

    git_row_tests! {
        conformance_git_sh_git_state_reads_same, GitCtx::posix, git_state_reads_same;
        conformance_git_sh_git_save_restore_round_trip, GitCtx::posix, git_save_restore_round_trip;
        conformance_git_sh_git_restore_refuses_present, GitCtx::posix, git_restore_refuses_present;
        conformance_git_sh_git_write_lock_refuses, GitCtx::posix, git_write_lock_refuses;
        conformance_git_sh_git_write_keeps_an_equal_byte_foreign_lock, GitCtx::posix, git_write_keeps_an_equal_byte_foreign_lock;
        conformance_git_sh_git_probe_denied_names_path, GitCtx::posix, git_probe_denied_names_path;
        conformance_git_sh_git_save_rm_refuses_foreign_path, GitCtx::posix, git_save_rm_refuses_foreign_path;
        conformance_git_sh_git_save_rm_named_repo, GitCtx::posix, git_save_rm_named_repo;
        conformance_git_sh_git_size_matches_manifest, GitCtx::posix, git_size_matches_manifest;
        conformance_git_sh_git_objects_list_same, GitCtx::posix, git_objects_list_same;
        conformance_git_sh_git_objects_fetch_round_trip, GitCtx::posix, git_objects_fetch_round_trip;
        conformance_git_sh_git_objects_refuse_bad_name, GitCtx::posix, git_objects_refuse_bad_name;
        conformance_git_sh_project_file_digests_same, GitCtx::posix, project_file_digests_same;
        conformance_git_sh_git_write_refuses_a_changed_target, GitCtx::posix, git_write_refuses_a_changed_target;
    }

    macro_rules! git_pwsh_row_tests {
        ($($name:ident, $row:ident;)*) => {
            $(
                #[tokio::test]
                async fn $name() {
                    if !common::pwsh_exec::gate(stringify!($row)) {
                        return;
                    }
                    let ctx = GitCtx::pwsh();
                    $row(&ctx).await;
                }
            )*
        };
    }

    git_pwsh_row_tests! {
        conformance_git_pwsh_git_state_reads_same, git_state_reads_same;
        conformance_git_pwsh_git_save_restore_round_trip, git_save_restore_round_trip;
        conformance_git_pwsh_git_restore_refuses_present, git_restore_refuses_present;
        conformance_git_pwsh_git_write_lock_refuses, git_write_lock_refuses;
        conformance_git_pwsh_git_write_keeps_an_equal_byte_foreign_lock, git_write_keeps_an_equal_byte_foreign_lock;
        conformance_git_pwsh_git_probe_denied_names_path, git_probe_denied_names_path;
        conformance_git_pwsh_git_save_rm_refuses_foreign_path, git_save_rm_refuses_foreign_path;
        conformance_git_pwsh_git_save_rm_named_repo, git_save_rm_named_repo;
        conformance_git_pwsh_git_size_matches_manifest, git_size_matches_manifest;
        conformance_git_pwsh_git_objects_list_same, git_objects_list_same;
        conformance_git_pwsh_git_objects_fetch_round_trip, git_objects_fetch_round_trip;
        conformance_git_pwsh_git_objects_refuse_bad_name, git_objects_refuse_bad_name;
        conformance_git_pwsh_project_file_digests_same, project_file_digests_same;
        conformance_git_pwsh_git_write_refuses_a_changed_target, git_write_refuses_a_changed_target;
    }

    /// Every row has a test for each host, so a row added without wiring fails
    /// here.
    #[test]
    fn git_rows_run_against_every_host() {
        let source = include_str!("deploy_host_conformance.rs");
        for row in [
            "git_state_reads_same",
            "git_save_restore_round_trip",
            "git_restore_refuses_present",
            "git_write_lock_refuses",
            "git_write_keeps_an_equal_byte_foreign_lock",
            "git_probe_denied_names_path",
            "git_save_rm_refuses_foreign_path",
            "git_save_rm_named_repo",
            "git_size_matches_manifest",
            "git_objects_list_same",
            "git_objects_fetch_round_trip",
            "git_objects_refuse_bad_name",
            "project_file_digests_same",
            "git_write_refuses_a_changed_target",
        ] {
            for host in ["local", "sh"] {
                let wired = format!("conformance_git_{host}_{row}, GitCtx::");
                assert!(source.contains(&wired), "row {row} is not run on {host}");
            }
            let wired = format!("conformance_git_pwsh_{row}, {row};");
            assert!(source.contains(&wired), "row {row} is not run on pwsh");
        }
    }
}
