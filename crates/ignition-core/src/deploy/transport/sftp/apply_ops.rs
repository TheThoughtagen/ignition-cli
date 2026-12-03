//! `impl ApplyHost for SftpTransport` for a Linux ssh node (Phase 23, 23-06).
//!
//! Everything under the scan lock is one `ssh` call that runs the uploaded
//! POSIX `sh` script (`scripts/commit.sh`) through a fixed, hash-checking stub
//! (D-01). Files are uploaded with `sftp` before the lock and nothing inside
//! it is a per-file round trip.
//!
//! Layout below the service account's home (Decision B(i)), the same as the
//! local host's below the data directory:
//!
//! ```text
//! <home>/ign-deploy/<gateway>/<mode>/ledger.json | journal.json
//! <home>/ign-deploy/<gateway>/<mode>/snapshots/<run>/...
//! <home>/ign-deploy/<gateway>/<mode>/staging/<run>/   commit.sh, work.tsv,
//!                                                      journal.<phase>.json,
//!                                                      record.applying.json,
//!                                                      ledger.json, files/<path>,
//!                                                      core/<path>
//! <home>/.ign-ctl-<nonce>/                             commit.sh, work.tsv and
//!                                                      the files of an
//!                                                      operation that belongs to
//!                                                      no staged run; removed
//!                                                      when the call returns
//! ```
//!
//! The remote command carries only fixed text, the script path, the
//! operation, three absolute roots and two SHA-256 values. Paths, hashes and
//! reasons travel inside `work.tsv`; the script answers with indices into it.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::Ordering;

use serde_json::Value;

use super::{Seen, SftpTransport};
use crate::deploy::apply::fingerprint::LEDGER_KEY;
use crate::deploy::apply::host::{
    ApplyHost, BatchReport, BatchSpec, Prepared, ProbeReport, restoring_journal,
};
use crate::deploy::apply::journal::{Journal, JournalPhase};
use crate::deploy::apply::record::{RECORD_MAX_BYTES, RunRecord};
use crate::deploy::apply::run_store::RunId;
use crate::deploy::layout::{KeyCollection, RelPath, core_key, split_key};
use crate::deploy::ledger::{
    LEDGER_FILE, LedgerRoot, journal_location, location_of, record_rel, staging_rel,
};
use crate::deploy::transport::batch::{
    POSIX_STUB, SCRIPT_PS1, SCRIPT_PS1_FILE, SCRIPT_SH, SCRIPT_SH_FILE, SeenJournal, WORK_FILE,
    WorkList, WorkOp, journal_file, record_file, script_ps1_sha256, script_sh_sha256,
};
use crate::deploy::transport::remote::{
    RemoteCommand, STUB_MISMATCH_EXIT, SftpOp, safe_remote_path,
};
use crate::deploy::transport::winps::{StubRoots, script_stub};
use crate::deploy::transport::{
    DeleteSet, MirrorReport, READ_MAX_FILE_BYTES, READ_MAX_TOTAL_BYTES, TreeReader,
    read_staged_copy,
};
use crate::deploy::tree::{RenderedTree, sha256_hex};
use crate::error::CoreError;

/// What the apply half needs: the target gateway and mode.
#[derive(Debug, Clone)]
pub(super) struct ApplySetup {
    pub(super) gateway: String,
    pub(super) mode: String,
}

/// Seconds a commit call may take beyond its work list's time budget before it
/// is killed: the ssh connect (`ssh.connect_timeout_s`, 10 s by default), the
/// script's start and its result. The script stops itself at the budget, so
/// this is a backstop for a host that blocks.
pub const COMMIT_EXEC_SLACK_S: u64 = 60;

/// The longest script-supplied text kept in an error.
const SCRIPT_TEXT_MAX: usize = 200;

/// A script-supplied sentence, reduced to printable ASCII and capped. The
/// script prints only fixed words and indices, but the host controls its
/// stdout, so nothing is trusted.
fn plain(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_ascii_graphic() || *c == ' ')
        .take(SCRIPT_TEXT_MAX)
        .collect()
}

/// The longest native path, in UTF-16 units, that the sftp server on a Windows
/// host still lists and serves (C7b, 2026-10-17: see `23-LIVE-CAPTURES.md`
/// `### C7b`). A snapshot or staging file below the account home whose path is
/// longer cannot be downloaded again, so a rollback could not read it back.
pub const WINDOWS_SNAPSHOT_PATH_MAX: usize = 259;

/// Why a Windows host cannot take `touched`, one sentence per refused path: the
/// copy this run would make below the account home (`snapshots\<run>\files\`
/// and `staging\<run>\files\`, the longer of the two decides) would be longer
/// than [`WINDOWS_SNAPSHOT_PATH_MAX`]. A `.core/` key (quick 261102-cef) is
/// measured where its copy really goes: its collection path below the `core\`
/// slot. Pure: `home_native` is the account home in native form, `run_len`
/// the length of the run id. The ledger key and paths that are not collection
/// paths are not checked here. At most the first five paths are named; the
/// rest are counted.
pub fn windows_long_path_problems(
    home_native: &str,
    gateway: &str,
    mode: &str,
    run_len: usize,
    touched: &[String],
) -> Vec<String> {
    let run = "r".repeat(run_len);
    let units = |text: &str| text.encode_utf16().count();
    let prefix_len = |slot: &str| {
        [
            format!("{home_native}\\ign-deploy\\{gateway}\\{mode}\\snapshots\\{run}\\{slot}\\"),
            format!("{home_native}\\ign-deploy\\{gateway}\\{mode}\\staging\\{run}\\{slot}\\"),
        ]
        .iter()
        .map(|p| units(p))
        .max()
        .unwrap_or(0)
    };
    let mut problems: Vec<String> = Vec::new();
    let mut refused = 0usize;
    for path in touched {
        if path == LEDGER_KEY {
            continue;
        }
        let total = match split_key(path) {
            (KeyCollection::Mode, bare) => prefix_len("files") + units(bare),
            (KeyCollection::Core, rest) => prefix_len("core") + units(rest),
        };
        if total > WINDOWS_SNAPSHOT_PATH_MAX {
            refused += 1;
            if problems.len() < 5 {
                problems.push(format!(
                    "{path} would be {total} characters long once copied below the account home, over the {WINDOWS_SNAPSHOT_PATH_MAX} the sftp server can reach, so a rollback could not download it"
                ));
            }
        }
    }
    if refused > problems.len() {
        problems.push(format!(
            "{} more path(s) are too long",
            refused - problems.len()
        ));
    }
    problems
}

/// The first `levels` components of `path`.
fn first_components(path: &str, levels: usize) -> String {
    path.split('/').take(levels).collect::<Vec<_>>().join("/")
}

/// The directory a script reported removed for the apply key `key`, as
/// `levels` components of its collection path, named by its key (`.core/`
/// for `core`, quick 261102-cef), or `None` when `levels` is not a number
/// from the key's floor ([`emptied_dir_floor`]) up to below the file itself.
///
/// [`emptied_dir_floor`]: crate::deploy::transport::emptied_dir_floor
fn removed_dir(key: &str, levels: &Value) -> Option<String> {
    let (collection, rest) = split_key(key);
    let levels = levels
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .filter(|n| *n >= crate::deploy::transport::emptied_dir_floor(key))
        .filter(|n| *n < rest.split('/').count())?;
    let dir = first_components(rest, levels);
    Some(match collection {
        KeyCollection::Mode => dir,
        KeyCollection::Core => core_key(&dir),
    })
}

impl SftpTransport {
    /// Bind the apply half ([`ApplyHost`]) to `gateway` and `mode`. Fails
    /// when either is not a name a run may write under.
    pub fn with_apply(mut self, gateway: &str, mode: &str) -> Result<Self, String> {
        if let Some(why) = component_problem_text(gateway) {
            return Err(format!("the gateway {why}"));
        }
        if let Some(why) = super::mirror_mode_problem(mode) {
            return Err(why);
        }
        self.apply = Some(ApplySetup {
            gateway: gateway.to_string(),
            mode: mode.to_string(),
        });
        Ok(self)
    }

    /// Test seam: take `home` as the account's home instead of asking the
    /// server. With `sftp -D <sftp-server>` the server's working directory is
    /// the test process's, which is not a place a test may write.
    #[doc(hidden)]
    pub fn with_home(self, home: &str) -> Self {
        let _ = self.home.set(home.trim_end_matches('/').to_string());
        self
    }

    /// The apply half of a node of either family (23-20: the PowerShell host
    /// has every operation the POSIX host has).
    fn apply_setup(&self, op: &str) -> Result<&ApplySetup, CoreError> {
        self.apply.as_ref().ok_or_else(|| {
            self.mirror_fail(
                op,
                "this transport has no apply half; build it with apply_host_for_node",
            )
        })
    }

    /// [`script_file`](Self::script_file) for the unit tests of the parent module.
    #[cfg(test)]
    pub(super) fn script_file_for_tests(&self) -> (&'static str, &'static str, String) {
        self.script_file()
    }

    /// The script this node's family runs: its file name, its text and the
    /// SHA-256 the stub compares.
    fn script_file(&self) -> (&'static str, &'static str, String) {
        if self.windows {
            (SCRIPT_PS1_FILE, SCRIPT_PS1, script_ps1_sha256())
        } else {
            (SCRIPT_SH_FILE, SCRIPT_SH, script_sh_sha256())
        }
    }

    /// The `ign-deploy/<gateway>/<mode>` directory below the home, the mode
    /// collection, both checked for a batch line.
    async fn apply_roots(&self, op: &str) -> Result<(String, String, String), CoreError> {
        let setup = self.apply_setup(op)?;
        let home = self.account_home().await?;
        let deploy = format!("{home}/ign-deploy/{}/{}", setup.gateway, setup.mode);
        let coll = format!("{}/config/resources/{}", self.data_dir, setup.mode);
        for root in [&deploy, &coll] {
            safe_remote_path(root)
                .map_err(|why| self.mirror_fail(op, format!("a root is unsafe: {why}")))?;
        }
        Ok((home, deploy, coll))
    }

    pub(super) fn staging_abs(&self, home: &str, run: &str) -> Result<String, CoreError> {
        let setup = self.apply_setup("prepare")?;
        let root = format!("{home}/{}", staging_rel(&setup.gateway, &setup.mode, run));
        safe_remote_path(&root).map_err(|why| {
            self.mirror_fail("prepare", format!("the staging root is unsafe: {why}"))
        })?;
        Ok(root)
    }

    /// Upload `entries` (a path below `root` and its size) from `local` into
    /// the staging directory `root`, creating the directories that are
    /// missing. Returns `false`, having written nothing, when `root` already
    /// exists and `must_be_new` is set.
    pub(super) async fn put_tree(
        &self,
        op: &str,
        root: &str,
        local: &Path,
        entries: &[(String, u64)],
        must_be_new: bool,
    ) -> Result<bool, CoreError> {
        // surveyed from the account home when the root lies below it (listed
        // first, so an unreadable home is `transport_failed`), else from
        // `/<first component>`: nothing at or above the home is listed or made
        let (base, rest) = self.survey_root(op, root).await?;
        let mut targets: Vec<Vec<String>> = Vec::new();
        let mut file_chains: Vec<Vec<String>> = Vec::new();
        for (rel, _) in entries {
            let mut chain = rest.clone();
            chain.extend(rel.split('/').map(str::to_string));
            file_chains.push(chain.clone());
            targets.push(chain);
        }
        targets.push(rest.clone());
        // the root is below the account home, whose listing may hold names a
        // batch line cannot carry; only the fixed names of the root are
        // looked up
        let mut budget = super::Budget::lenient();
        let seen = self.survey(op, &base, &targets, &mut budget).await?;
        if must_be_new && seen.get(&rest) == Some(&Seen::Dir) {
            return Ok(false);
        }
        for (chain, (rel, _)) in file_chains.iter().zip(entries) {
            if matches!(seen.get(chain), Some(Seen::Dir)) {
                return Err(self.mirror_fail(
                    op,
                    format!("{rel} exists in the staging root and is a directory"),
                ));
            }
        }
        if matches!(seen.get(&rest), Some(Seen::File(_))) {
            return Err(self.mirror_fail(
                op,
                format!("the staging root {root:?} is a file, not a directory"),
            ));
        }
        let mut missing = Self::dirs_to_make(&seen, &file_chains);
        for len in 1..=rest.len() {
            let chain = rest[..len].to_vec();
            if seen.get(&chain) == Some(&Seen::Missing) {
                missing.insert(chain);
            }
        }
        self.make_dirs(op, &base, &missing).await?;
        let puts: Vec<(SftpOp, u64)> = entries
            .iter()
            .map(|(rel, size)| {
                (
                    SftpOp::Put {
                        local: rel
                            .split('/')
                            .fold(local.to_path_buf(), |path, part| path.join(part)),
                        remote: format!("{root}/{rel}"),
                    },
                    *size,
                )
            })
            .collect();
        self.run_chunked(op, puts).await?;
        Ok(true)
    }

    /// The remote command that runs the staged script's `op`.
    fn script_command(
        &self,
        op: &str,
        stage: &str,
        coll: &str,
        deploy: &str,
        work_sha: &str,
    ) -> Result<RemoteCommand, CoreError> {
        let script = format!("{stage}/{SCRIPT_SH_FILE}");
        let script_sha = script_sh_sha256();
        RemoteCommand::posix(&[
            "sh",
            "-c",
            POSIX_STUB,
            "ign-stub",
            &script,
            op,
            stage,
            coll,
            deploy,
            &script_sha,
            work_sha,
        ])
        .map_err(|why| self.mirror_fail(op, why))
    }

    /// Run `op` from the staging directory `stage`, which holds the script and
    /// the work list hashing to `work_sha`.
    ///
    /// `budget_s` is the work list's time budget when it has one (a commit).
    /// The script stops itself at the budget; the call as a whole may take
    /// [`COMMIT_EXEC_SLACK_S`] more (ssh connect, the script's start and its
    /// result) and is killed after that instead of after `ssh.op_timeout_s`
    /// (1050 s by default), so a blocked host cannot keep a commit running
    /// long after the lock lapsed (review WR-04).
    async fn exec_script(
        &self,
        op: &str,
        stage: &str,
        coll: &str,
        deploy: &str,
        work_sha: &str,
        budget_s: Option<u32>,
    ) -> Result<Value, CoreError> {
        let limit = budget_s.map(|budget| {
            std::time::Duration::from_secs(u64::from(budget) + COMMIT_EXEC_SLACK_S)
                .min(self.shell.op_timeout())
        });
        if self.windows {
            return self
                .exec_stub(op, stage, coll, deploy, work_sha, limit)
                .await;
        }
        let command = self.script_command(op, stage, coll, deploy, work_sha)?;
        match limit {
            Some(limit) => self.shell.exec_posix_within(op, &command, limit).await,
            None => self.shell.exec_posix(op, &command).await,
        }
    }

    /// The Windows call: ONE `exec_powershell` of the fixed stub, which checks
    /// the SHA-256 of the uploaded `commit.ps1` and `work.tsv` and then runs
    /// the script's `op` (D-01). The roots go in native form; no path is in the
    /// command text.
    async fn exec_stub(
        &self,
        op: &str,
        stage: &str,
        coll: &str,
        deploy: &str,
        work_sha: &str,
        limit: Option<std::time::Duration>,
    ) -> Result<Value, CoreError> {
        let roots = StubRoots {
            staging: super::windows_native_path(stage),
            collection: super::windows_native_path(coll),
            deploy: super::windows_native_path(deploy),
        };
        let stub = script_stub(&script_ps1_sha256(), work_sha, op, &roots);
        let ran = match limit {
            Some(limit) => self.shell.exec_powershell_within(&stub, limit).await,
            None => self.shell.exec_powershell(&stub).await,
        };
        ran.map_err(|err| match err {
            CoreError::TransportFailed {
                operation,
                node,
                detail,
            } if detail.contains(&format!("exit code {STUB_MISMATCH_EXIT}")) => {
                CoreError::TransportFailed {
                    operation,
                    node,
                    detail: format!(
                        "{op}: the staged script or work list does not match its hash; nothing ran"
                    ),
                }
            }
            other => other,
        })
    }

    /// A fresh directory name below the home for one operation's files.
    pub(super) fn ctl_name(&self) -> String {
        let seq = self.ctl_seq.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        format!(".ign-ctl-{:x}-{seq:x}-{nanos:x}", std::process::id())
    }

    /// Run `op` for `work` from a throw-away directory below the home: upload
    /// the script, the work list and `extra` files (a name may hold `/`), run,
    /// remove them. The directory is removed whether or not the run succeeded.
    async fn run_ctl(
        &self,
        op: &str,
        work: &WorkList,
        extra: &[(String, Vec<u8>)],
        coll: &str,
        deploy: &str,
    ) -> Result<Value, CoreError> {
        let home = self.account_home().await?;
        let ctl = format!("{home}/{}", self.ctl_name());
        self.run_ctl_in(op, &ctl, work, extra, coll, deploy).await
    }

    /// [`run_ctl`](Self::run_ctl) in the directory `ctl`, which the work list
    /// may already name (a mirror's `S` record).
    async fn run_ctl_in(
        &self,
        op: &str,
        ctl: &str,
        work: &WorkList,
        extra: &[(String, Vec<u8>)],
        coll: &str,
        deploy: &str,
    ) -> Result<Value, CoreError> {
        safe_remote_path(ctl).map_err(|why| {
            self.mirror_fail(op, format!("the control directory is unsafe: {why}"))
        })?;
        let lines = work.to_lines();
        let work_sha = sha256_hex(&lines);
        let (script_name, script_text, _) = self.script_file();
        let mut files: Vec<(String, Vec<u8>)> = vec![
            (script_name.to_string(), script_text.as_bytes().to_vec()),
            (WORK_FILE.to_string(), lines),
        ];
        files.extend(extra.iter().cloned());
        let temp = tempfile::Builder::new()
            .prefix("ign-ctl-")
            .tempdir()
            .map_err(|e| {
                self.mirror_fail(op, format!("cannot create a temp dir ({:?})", e.kind()))
            })?;
        let local = |name: &str| {
            name.split('/')
                .fold(temp.path().to_path_buf(), |path, part| path.join(part))
        };
        let mut dirs: std::collections::BTreeSet<(usize, String)> =
            std::collections::BTreeSet::new();
        for (name, bytes) in &files {
            let target = local(name);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    self.mirror_fail(op, format!("cannot stage {name} ({:?})", e.kind()))
                })?;
            }
            std::fs::write(&target, bytes).map_err(|e| {
                self.mirror_fail(op, format!("cannot stage {name} ({:?})", e.kind()))
            })?;
            let parts: Vec<&str> = name.split('/').collect();
            for len in 1..parts.len() {
                dirs.insert((len, parts[..len].join("/")));
            }
        }
        let mut upload = vec![SftpOp::Mkdir {
            path: ctl.to_string(),
        }];
        for (_, dir) in &dirs {
            upload.push(SftpOp::Mkdir {
                path: format!("{ctl}/{dir}"),
            });
        }
        for (name, _) in &files {
            upload.push(SftpOp::Put {
                local: local(name),
                remote: format!("{ctl}/{name}"),
            });
        }
        let ran = async {
            self.run_batch(op, upload).await?;
            self.exec_script(op, ctl, coll, deploy, &work_sha, None)
                .await
        }
        .await;
        if ran.is_err() {
            // The script removes its own control directory when it exits. When
            // it never ran (a refused upload, a stub that refused, a lost
            // connection) every file is still where it was put, so they are
            // removed here, best effort: a leftover control directory is
            // harmless and the run's own error is what the caller needs.
            let mut cleanup: Vec<SftpOp> = files
                .iter()
                .map(|(name, _)| SftpOp::Rm {
                    path: format!("{ctl}/{name}"),
                })
                .collect();
            for (_, dir) in dirs.iter().rev() {
                cleanup.push(SftpOp::Rmdir {
                    path: format!("{ctl}/{dir}"),
                });
            }
            cleanup.push(SftpOp::Rmdir {
                path: ctl.to_string(),
            });
            let _ = self.run_batch(op, cleanup).await;
        }
        ran
    }

    /// `ok` of a script result: `Some(true)` for 1, `Some(false)` for 0.
    fn result_ok(&self, op: &str, value: &Value) -> Result<bool, CoreError> {
        match value.get("ok").and_then(Value::as_i64) {
            Some(1) => Ok(true),
            Some(0) => Ok(false),
            _ => Err(self.mirror_fail(op, "the script result is malformed (ok)")),
        }
    }

    /// The error a refusing script result (`ok` 0) stands for.
    async fn refusal(&self, op: &str, value: &Value, work: Option<&WorkList>) -> CoreError {
        let code = value.get("err").and_then(Value::as_str).unwrap_or("");
        let detail = plain(value.get("detail").and_then(Value::as_str).unwrap_or(""));
        match code {
            "journal_present" => self.journal_present().await,
            "staged" => {
                let bad: Vec<String> = value
                    .get("bad")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(|item| staged_name(item, work))
                            .collect()
                    })
                    .unwrap_or_default();
                self.mirror_fail(
                    op,
                    format!(
                        "the staged copy on the host does not match its SHA-256 for {}; nothing was changed",
                        super::named(&bad)
                    ),
                )
            }
            "held" => {
                let bad: Vec<String> = value
                    .get("bad")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(|item| staged_name(item, work))
                            .collect()
                    })
                    .unwrap_or_default();
                self.mirror_fail(
                    op,
                    format!(
                        "{} could not be read because another process holds it open; nothing was changed",
                        super::named(&bad)
                    ),
                )
            }
            _ => match crate::deploy::transport::core_probe_problem(code)
                .or_else(|| crate::deploy::transport::gateway_acl_problem(code).map(str::to_string))
            {
                Some(text) => self.mirror_fail(op, format!("{text}; nothing was changed")),
                None => {
                    self.mirror_fail(op, format!("the host refused: {detail} ({})", plain(code)))
                }
            },
        }
    }

    /// `deploy_journal_present`, naming the run that holds the journal.
    async fn journal_present(&self) -> CoreError {
        let (gateway, mode) = match &self.apply {
            Some(setup) => (setup.gateway.clone(), setup.mode.clone()),
            None => (String::new(), String::new()),
        };
        let location = journal_location(LedgerRoot::AccountHome, &gateway, &mode);
        let run_id = match self.read_journal(&gateway, &mode).await {
            Ok(Some(bytes)) => Journal::parse(&location, &bytes, &gateway, &mode)
                .map(|j| j.run_id)
                .unwrap_or_else(|_| "unknown".to_string()),
            _ => "unknown".to_string(),
        };
        CoreError::DeployJournalPresent {
            run_id,
            env: "<env>".to_string(),
            location,
            recover_with: None,
        }
    }

    /// The journal in place, as the work list names it: absent, or the hash of
    /// the one that belongs to `run_id`. A journal of another run is
    /// `deploy_journal_present`; it is never overwritten or removed.
    async fn journal_of_run(&self, run_id: &str) -> Result<SeenJournal, CoreError> {
        let Some(setup) = &self.apply else {
            return Err(self.mirror_fail("journal", "this transport has no apply half"));
        };
        let location = journal_location(LedgerRoot::AccountHome, &setup.gateway, &setup.mode);
        match self.read_journal(&setup.gateway, &setup.mode).await? {
            None => Ok(SeenJournal::Absent),
            Some(bytes) => {
                let theirs = Journal::parse(&location, &bytes, &setup.gateway, &setup.mode)?;
                if theirs.run_id != run_id {
                    return Err(CoreError::DeployJournalPresent {
                        run_id: theirs.run_id,
                        env: "<env>".to_string(),
                        location,
                        recover_with: None,
                    });
                }
                Ok(SeenJournal::Hash(sha256_hex(&bytes)))
            }
        }
    }

    /// The report of a commit or restore result; its indices point into
    /// `work`.
    fn batch_report(
        &self,
        op: &str,
        value: &Value,
        work: &WorkList,
    ) -> Result<BatchReport, CoreError> {
        let restoring = work.op == WorkOp::Restore;
        let malformed =
            |what: &str| self.mirror_fail(op, format!("the script result is malformed ({what})"));
        let phase = match value.get("phase").and_then(Value::as_str) {
            Some("snapshotting") => JournalPhase::Snapshotting,
            Some("ready") => JournalPhase::Ready,
            Some("writing") => JournalPhase::Writing,
            Some("written") => JournalPhase::Written,
            Some("restoring") => JournalPhase::Restoring,
            _ => return Err(malformed("phase")),
        };
        let (moved_limit, deleted_limit) = if restoring {
            (work.restores.len(), work.restores.len())
        } else {
            (work.writes.len(), work.deletes.len())
        };
        let indices = |key: &str, limit: usize| -> Result<Vec<usize>, CoreError> {
            let items = value
                .get(key)
                .and_then(Value::as_array)
                .ok_or_else(|| malformed(key))?;
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let n = item
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .filter(|n| *n < limit)
                    .ok_or_else(|| malformed(key))?;
                out.push(n);
            }
            Ok(out)
        };
        let moved = indices("moved", moved_limit)?;
        let deleted = indices("deleted", deleted_limit)?;
        let mut removed = std::collections::BTreeSet::new();
        for pair in value
            .get("dirs")
            .and_then(Value::as_array)
            .ok_or_else(|| malformed("dirs"))?
        {
            let pair = pair
                .as_array()
                .filter(|p| p.len() == 2)
                .ok_or_else(|| malformed("dirs"))?;
            let index = pair[0]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .filter(|n| *n < deleted_limit)
                .ok_or_else(|| malformed("dirs"))?;
            let path = if restoring {
                work.restores[index].path.as_str()
            } else {
                work.deletes[index].path.as_str()
            };
            removed.insert(removed_dir(path, &pair[1]).ok_or_else(|| malformed("dirs"))?);
        }
        let mut stale_paths: Vec<String> = Vec::new();
        for item in value
            .get("stale")
            .and_then(Value::as_array)
            .ok_or_else(|| malformed("stale"))?
        {
            let item = item.as_str().ok_or_else(|| malformed("stale"))?;
            stale_paths.push(stale_path(item, work).ok_or_else(|| malformed("stale"))?);
        }
        let failure = match value.get("fail") {
            Some(Value::Null) | None => None,
            Some(Value::String(text)) => Some(plain(text)),
            Some(_) => return Err(malformed("fail")),
        };
        // `deadline` is 1 only when the script stopped on its time budget;
        // a result without the key is a script that has no budget.
        let deadline = match value.get("deadline") {
            None => false,
            Some(v) => match v.as_u64() {
                Some(0) => false,
                Some(1) => true,
                _ => return Err(malformed("deadline")),
            },
        };
        let mut report = BatchReport {
            phase,
            stale: false,
            moved,
            deleted,
            removed_dirs: removed.into_iter().collect(),
            failure,
            deadline,
        };
        if !stale_paths.is_empty() {
            stale_paths.sort();
            let named: Vec<&str> = stale_paths.iter().take(10).map(String::as_str).collect();
            let more = stale_paths.len().saturating_sub(10);
            report.stale = true;
            report.failure = Some(format!(
                "{} path(s) are not what the plan was made against: {}{}",
                stale_paths.len(),
                named.join(", "),
                if more > 0 {
                    format!(" and {more} more")
                } else {
                    String::new()
                }
            ));
        }
        Ok(report)
    }
}

impl SftpTransport {
    /// `TreeMirror::commit` of a Linux or Windows node (D-01): the staged copies, the
    /// delete set and the collection go into one work list and the uploaded
    /// script's `mirror` op does every check, move, delete and emptied-directory
    /// removal in ONE call. `Separate` moves the copies staged at `remote_root`;
    /// `InPlace` has no copy on the host, so the local staged copies are
    /// uploaded with the script into a control directory and moved from there.
    pub(super) async fn mirror_commit_script(
        &self,
        local: &Path,
        files: &[(RelPath, String)],
        remote_root: Option<&str>,
        owner: &str,
        delete_set: &DeleteSet,
    ) -> Result<MirrorReport, CoreError> {
        const OP: &str = "commit";
        let (setup, _sizes) = self
            .mirror_precheck(local, files, remote_root, owner, delete_set)
            .await?;
        let mode = setup.mode.clone();
        let coll = format!("{}/config/resources/{mode}", self.data_dir);
        safe_remote_path(&coll)
            .map_err(|why| self.mirror_fail(OP, format!("the collection is unsafe: {why}")))?;
        let home = self.account_home().await?;
        let mut deletes: Vec<RelPath> = delete_set.files.to_vec();
        deletes.sort();

        let ctl = format!("{home}/{}", self.ctl_name());
        let (source, extra): (String, Vec<(String, Vec<u8>)>) = match remote_root {
            Some(root) => (root.to_string(), Vec::new()),
            None => {
                let (base, copies) = (local.to_path_buf(), files.to_vec());
                let read = tokio::task::spawn_blocking(move || {
                    let mut out = Vec::with_capacity(copies.len());
                    for (path, sha) in &copies {
                        out.push((format!("files/{path}"), read_staged_copy(&base, path, sha)?));
                    }
                    Ok::<_, String>(out)
                })
                .await
                .map_err(|e| CoreError::Internal(format!("sftp commit task failed: {e}")))?
                .map_err(|why| self.mirror_fail(OP, why))?;
                (format!("{ctl}/files"), read)
            }
        };
        // the PowerShell script takes the staged files directory in native
        // form (`C:\a\b`), the POSIX one in the sftp spelling
        let source = if self.windows {
            super::windows_native_path(&source)
        } else {
            source
        };
        let work = WorkList::for_mirror(&mode, &source, files, &deletes)
            .map_err(|why| self.mirror_fail(OP, why))?;
        // the script's operation is `mirror`; every error of this commit is
        // still named `commit`
        let value = self
            .run_ctl_in("mirror", &ctl, &work, &extra, &coll, &home)
            .await?;
        if !self.result_ok(OP, &value)? {
            return Err(self.mirror_refusal(&value, &work, &mode, remote_root));
        }
        self.mirror_report(&value, &work, &mode)
    }

    /// The path an `at` (`W3`, `X1`, `R`, `C`) of a mirror refusal names.
    fn mirror_at(work: &WorkList, mode: &str, at: &str) -> String {
        match at {
            "R" => "config/resources".to_string(),
            "C" => format!("the {mode} collection"),
            _ => {
                let (kind, number) =
                    at.split_at(at.find(|c: char| c.is_ascii_digit()).unwrap_or(at.len()));
                let n: Option<usize> = number.parse().ok();
                match (kind, n) {
                    ("W", Some(n)) => work.writes.get(n).map(|w| w.path.as_str().to_string()),
                    ("X", Some(n)) => work.mirror_deletes.get(n).map(|p| p.as_str().to_string()),
                    _ => None,
                }
                .unwrap_or_else(|| "a path".to_string())
            }
        }
    }

    fn mirror_refusal(
        &self,
        value: &Value,
        work: &WorkList,
        mode: &str,
        root: Option<&str>,
    ) -> CoreError {
        const OP: &str = "commit";
        let code = value.get("err").and_then(Value::as_str).unwrap_or("");
        let at = value.get("at").and_then(Value::as_str).unwrap_or("");
        let shown = Self::mirror_at(work, mode, at);
        let detail = match code {
            "staged" => {
                let bad: Vec<String> = value
                    .get("bad")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(|item| Self::mirror_at(work, mode, item))
                            .collect()
                    })
                    .unwrap_or_default();
                let removed = value.get("removed").and_then(Value::as_u64).unwrap_or(0);
                let place = root.unwrap_or("the upload directory");
                format!(
                    "the staged copy on the host is missing or does not match its SHA-256 for {}; nothing was changed. {removed} staged copies were removed from {place} (empty directories remain).",
                    super::named(&bad)
                )
            }
            "symlink" => format!(
                "{shown} is or is below a symlink; symlinks are refused; nothing was changed"
            ),
            "not_regular" => format!(
                "{shown} is not a regular file, or a file stands where a directory must be; nothing was changed"
            ),
            "not_file" => format!(
                "{shown} is not a regular file in the {mode} collection; nothing was changed"
            ),
            "is_dir" => {
                format!("{shown} is a directory in the {mode} collection; nothing was changed")
            }
            "resources" => {
                "config/resources is not a directory; is data_dir a gateway data directory?"
                    .to_string()
            }
            "coll_not_dir" => format!("the {mode} collection is not a directory"),
            _ => match crate::deploy::transport::gateway_acl_problem(code) {
                Some(text) => format!("{text}; nothing was changed"),
                None => format!(
                    "the host refused: {} ({})",
                    plain(value.get("detail").and_then(Value::as_str).unwrap_or("")),
                    plain(code)
                ),
            },
        };
        self.mirror_fail(OP, detail)
    }

    /// The report of a mirror result, or the error of a commit that stopped
    /// part-way.
    fn mirror_report(
        &self,
        value: &Value,
        work: &WorkList,
        mode: &str,
    ) -> Result<MirrorReport, CoreError> {
        const OP: &str = "commit";
        let malformed =
            |what: &str| self.mirror_fail(OP, format!("the script result is malformed ({what})"));
        let indices = |key: &str, limit: usize| -> Result<Vec<usize>, CoreError> {
            value
                .get(key)
                .and_then(Value::as_array)
                .ok_or_else(|| malformed(key))?
                .iter()
                .map(|item| {
                    item.as_u64()
                        .and_then(|n| usize::try_from(n).ok())
                        .filter(|n| *n < limit)
                        .ok_or_else(|| malformed(key))
                })
                .collect()
        };
        let moved = indices("moved", work.writes.len())?;
        let deleted = indices("deleted", work.mirror_deletes.len())?;
        if let Some(fail) = value.get("fail").filter(|v| !v.is_null()) {
            let reason = plain(fail.as_str().ok_or_else(|| malformed("fail"))?);
            let stopped = reason
                .strip_prefix("write ")
                .and_then(|r| r.split_once(':'))
                .and_then(|(n, _)| n.parse::<usize>().ok())
                .and_then(|n| work.writes.get(n).map(|w| w.path.as_str().to_string()))
                .or_else(|| {
                    reason
                        .strip_prefix("delete ")
                        .and_then(|r| r.split_once(':'))
                        .and_then(|(n, _)| n.parse::<usize>().ok())
                        .and_then(|n| work.mirror_deletes.get(n).map(|p| p.as_str().to_string()))
                })
                .unwrap_or_else(|| "a path".to_string());
            let detail = if reason.contains("does not match its hash") {
                format!(
                    "content changed on the host during commit: the {mode} collection holds content that does not match the staged SHA-256 for {stopped}; the {} written files were not rolled back and no delete was run",
                    moved.len()
                )
            } else {
                format!(
                    "the commit stopped at {stopped}: {reason}; {} of {} files were written and {} deleted, and nothing was rolled back",
                    moved.len(),
                    work.writes.len(),
                    deleted.len()
                )
            };
            return Err(self.mirror_fail(OP, detail));
        }
        let mut removed = std::collections::BTreeSet::new();
        for pair in value
            .get("dirs")
            .and_then(Value::as_array)
            .ok_or_else(|| malformed("dirs"))?
        {
            let pair = pair
                .as_array()
                .filter(|p| p.len() == 2)
                .ok_or_else(|| malformed("dirs"))?;
            let index = pair[0]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .filter(|n| *n < work.mirror_deletes.len())
                .ok_or_else(|| malformed("dirs"))?;
            let path = work.mirror_deletes[index].as_str();
            let levels = pair[1]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .filter(|n| *n >= crate::deploy::transport::emptied_dir_floor(path))
                .filter(|n| *n < path.split('/').count())
                .ok_or_else(|| malformed("dirs"))?;
            removed.insert(first_components(path, levels));
        }
        Ok(MirrorReport {
            written: moved
                .iter()
                .map(|i| work.writes[*i].path.as_str().to_string())
                .collect(),
            deleted: deleted
                .iter()
                .map(|i| work.mirror_deletes[*i].as_str().to_string())
                .collect(),
            removed_dirs: removed.into_iter().collect(),
        })
    }
}

/// The rendered bytes of the apply key `key`: the render is unrouted, so a
/// `.core/` key reads its collection path.
fn rendered_bytes<'a>(tree: &'a RenderedTree, key: &RelPath) -> Option<&'a Vec<u8>> {
    let path = RelPath::new(split_key(key.as_str()).1).ok()?;
    tree.files.get(&path)
}

/// `jiff`-free helper: the text of a `component_problem`.
fn component_problem_text(name: &str) -> Option<&'static str> {
    crate::deploy::component_problem(name)
}

/// The path a stale or bad index names, as `W3`, `D1`, `P2`, `L`.
fn stale_path(item: &str, work: &WorkList) -> Option<String> {
    if item == "L" {
        return Some(LEDGER_KEY.to_string());
    }
    let (kind, number) = item.split_at(item.find(|c: char| c.is_ascii_digit())?);
    let n: usize = number.parse().ok()?;
    match kind {
        "W" => work.writes.get(n).map(|w| w.path.as_str().to_string()),
        "D" => work.deletes.get(n).map(|d| d.path.as_str().to_string()),
        "P" => work.restores.get(n).map(|r| r.path.clone()),
        _ => None,
    }
}

/// The name of a staged entry a script reported, for an error.
fn staged_name(item: &str, work: Option<&WorkList>) -> String {
    if let Some(file) = item.strip_prefix('F') {
        return plain(file);
    }
    work.and_then(|w| stale_path(item, w))
        .unwrap_or_else(|| "a staged file".to_string())
}

/// What `probe` says for each problem word the script reports.
fn probe_problem(code: &str) -> String {
    match code {
        "coll_symlink" => "the mode collection is a symlink",
        "coll_unwritable" => "the mode collection is not writable",
        "coll_not_dir" => "the mode collection is not a directory",
        "resources_unwritable" => {
            "config/resources is not writable, so the mode collection cannot be created"
        }
        "resources_missing" => {
            "config/resources does not exist; is data_dir a gateway data directory?"
        }
        "deploy_symlink" => "the ign-deploy directory is or is below a symlink",
        "deploy_not_dir" => "a level of the ign-deploy directory is not a directory",
        "deploy_uncreatable" => "the ign-deploy directory cannot be created or opened",
        "deploy_unwritable" => "the ign-deploy directory is not writable",
        _ => {
            return crate::deploy::transport::core_probe_problem(code)
                .or_else(|| crate::deploy::transport::gateway_acl_problem(code).map(str::to_string))
                .unwrap_or_else(|| {
                    "the host reported a problem this build does not know".to_string()
                });
        }
    }
    .to_string()
}

impl SftpTransport {
    /// The path an index of a fingerprint list names.
    fn fingerprint_hashes(
        &self,
        value: &Value,
        paths: &[String],
    ) -> Result<BTreeMap<String, Option<String>>, CoreError> {
        const OP: &str = "fingerprint";
        let items = value
            .get("hashes")
            .and_then(Value::as_array)
            .filter(|items| items.len() == paths.len())
            .ok_or_else(|| self.mirror_fail(OP, "the script result is malformed (hashes)"))?;
        let mut out = BTreeMap::new();
        for (path, item) in paths.iter().zip(items) {
            let text = item
                .as_str()
                .ok_or_else(|| self.mirror_fail(OP, "the script result is malformed (hash)"))?;
            let hash = if text == "-" {
                None
            } else if text.len() == 64
                && text
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                Some(text.to_string())
            } else {
                return Err(self.mirror_fail(OP, "the script result is malformed (hash)"));
            };
            out.insert(path.clone(), hash);
        }
        Ok(out)
    }

    /// Download the regular files below the host's directory `chain` (below
    /// the account home) into `out`, level by level, and hash each one here.
    /// Symlinks and special files are refused; the caps of the read side apply.
    async fn download_snapshot(
        &self,
        op: &str,
        remote: &str,
        out: &Path,
    ) -> Result<BTreeMap<String, String>, CoreError> {
        let mut hashes = BTreeMap::new();
        let mut files: Vec<(String, u64)> = Vec::new();
        let mut frontier: Vec<String> = vec![String::new()];
        let mut budget = super::Budget::default();
        let mut total: u64 = 0;
        while !frontier.is_empty() {
            let dirs: Vec<String> = frontier
                .iter()
                .map(|rel| {
                    if rel.is_empty() {
                        remote.to_string()
                    } else {
                        format!("{remote}/{rel}")
                    }
                })
                .collect();
            let listings = self.list_level_as(op, &dirs, &mut budget).await?;
            let mut next = Vec::new();
            for (rel, entries) in frontier.iter().zip(listings) {
                for entry in entries {
                    if let Some(why) = crate::deploy::component_problem(&entry.name) {
                        return Err(self.mirror_fail(op, format!("a snapshot entry name {why}")));
                    }
                    let child = if rel.is_empty() {
                        entry.name.clone()
                    } else {
                        format!("{rel}/{}", entry.name)
                    };
                    match entry.kind {
                        super::EntryKind::Dir => {
                            std::fs::create_dir(
                                child
                                    .split('/')
                                    .fold(out.to_path_buf(), |path, part| path.join(part)),
                            )
                            .map_err(|e| {
                                self.mirror_fail(
                                    op,
                                    format!("cannot create {child} ({})", e.kind()),
                                )
                            })?;
                            next.push(child);
                        }
                        super::EntryKind::File => {
                            if entry.size > READ_MAX_FILE_BYTES {
                                return Err(self.mirror_fail(
                                    op,
                                    format!("{child} in the snapshot is over the file cap"),
                                ));
                            }
                            total = total.saturating_add(entry.size);
                            if total > READ_MAX_TOTAL_BYTES {
                                return Err(
                                    self.mirror_fail(op, "the snapshot exceeds the total size cap")
                                );
                            }
                            files.push((child, entry.size));
                        }
                        _ => {
                            return Err(self.mirror_fail(
                                op,
                                format!(
                                    "{child} in the snapshot is not a regular file or directory"
                                ),
                            ));
                        }
                    }
                }
            }
            frontier = next;
        }
        let mut next = 0usize;
        let mut downloaded = 0u64;
        while next < files.len() {
            let mut ops = Vec::new();
            let mut chunk = 0u64;
            let start = next;
            while next < files.len() && ops.len() < super::DOWNLOAD_CHUNK_FILES {
                let (rel, size) = &files[next];
                if !ops.is_empty() && chunk + size > super::DOWNLOAD_CHUNK_BYTES {
                    break;
                }
                ops.push(SftpOp::Get {
                    remote: format!("{remote}/{rel}"),
                    local: rel
                        .split('/')
                        .fold(out.to_path_buf(), |path, part| path.join(part)),
                });
                chunk += size;
                next += 1;
            }
            let limit = downloaded + chunk + super::DOWNLOAD_SLACK_BYTES;
            self.run_download(op, &ops, out, limit).await?;
            let root = out.to_path_buf();
            let wanted: Vec<(String, u64)> = files[start..next].to_vec();
            let got =
                tokio::task::spawn_blocking(move || -> Result<Vec<(String, String)>, String> {
                    let mut got = Vec::new();
                    for (rel, size) in &wanted {
                        let bytes = super::read_downloaded(
                            &root,
                            Path::new(rel),
                            *size,
                            READ_MAX_FILE_BYTES,
                        )
                        .map_err(|_| format!("{rel} could not be read back as listed"))?;
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::PermissionsExt;
                            std::fs::set_permissions(
                                root.join(rel),
                                std::fs::Permissions::from_mode(0o600),
                            )
                            .map_err(|e| format!("cannot restrict {rel} ({})", e.kind()))?;
                        }
                        got.push((rel.clone(), sha256_hex(&bytes)));
                    }
                    Ok(got)
                })
                .await
                .map_err(|e| CoreError::Internal(format!("sftp snapshot task failed: {e}")))?
                .map_err(|why| self.mirror_fail(op, why))?;
            hashes.extend(got);
            downloaded = tokio::task::spawn_blocking({
                let root = out.to_path_buf();
                move || super::dir_bytes(&root)
            })
            .await
            .map_err(|e| CoreError::Internal(format!("sftp snapshot task failed: {e}")))?;
        }
        Ok(hashes)
    }
}

impl SftpTransport {
    /// The script's writability probe for a run that touches `touched`: the
    /// plain probe, plus the `core` checks for a `.core/` key (quick
    /// 261102-cef, P10; [`WorkList::for_probe_paths`]).
    async fn probe_core(&self, touched: &[String]) -> Result<ProbeReport, CoreError> {
        const OP: &str = "probe";
        let setup = self.apply_setup(OP)?;
        let work = WorkList::for_probe_paths(&setup.gateway, &setup.mode, touched)
            .map_err(|why| self.mirror_fail(OP, why))?;
        let (_, deploy, coll) = self.apply_roots(OP).await?;
        let value = self.run_ctl(OP, &work, &[], &coll, &deploy).await?;
        if !self.result_ok(OP, &value)? {
            return Err(self.refusal(OP, &value, None).await);
        }
        let problems: Vec<String> = value
            .get("problems")
            .and_then(Value::as_array)
            .ok_or_else(|| self.mirror_fail(OP, "the script result is malformed (problems)"))?
            .iter()
            .map(|item| item.as_str().map(probe_problem))
            .collect::<Option<_>>()
            .ok_or_else(|| self.mirror_fail(OP, "the script result is malformed (problems)"))?;
        Ok(ProbeReport {
            writable: problems.is_empty(),
            problems,
        })
    }
}

#[async_trait::async_trait]
impl ApplyHost for SftpTransport {
    async fn probe(&self) -> Result<ProbeReport, CoreError> {
        self.probe_core(&[]).await
    }

    async fn probe_paths(&self, touched: &[String]) -> Result<ProbeReport, CoreError> {
        if !self.windows {
            return self.probe_core(touched).await;
        }
        const OP: &str = "probe";
        // A Windows node refuses, in Rust and before anything is written, a
        // path whose copy below the account home the sftp server could not
        // reach again (C7a-8, C7b). The script's own probe runs only after
        // this gate.
        let setup = self.apply_setup(OP)?;
        let home = self.account_home().await?;
        let run_len = RunId::generate().as_str().len();
        let problems = windows_long_path_problems(
            &super::windows_native_path(&home),
            &setup.gateway,
            &setup.mode,
            run_len,
            touched,
        );
        if !problems.is_empty() {
            return Ok(ProbeReport {
                writable: false,
                problems,
            });
        }
        self.probe_core(touched).await
    }

    async fn prepare(&self, spec: &BatchSpec, tree: &RenderedTree) -> Result<Prepared, CoreError> {
        const OP: &str = "prepare";
        let setup = self.apply_setup(OP)?;
        if spec.gateway != setup.gateway || spec.mode != setup.mode {
            return Err(self.mirror_fail(
                OP,
                "the spec names a different gateway or mode than this host",
            ));
        }
        if let Some(problem) = spec.problem() {
            return Err(self.mirror_fail(OP, format!("the batch is not valid: {problem}")));
        }
        let work = WorkList::from_spec(spec).map_err(|why| self.mirror_fail(OP, why))?;
        let mut total: u64 = 0;
        for op in &spec.writes {
            let Some(bytes) = rendered_bytes(tree, &op.path) else {
                return Err(
                    self.mirror_fail(OP, format!("{} is not in the rendered tree", op.path))
                );
            };
            if bytes.len() as u64 > READ_MAX_FILE_BYTES || sha256_hex(bytes) != op.sha256 {
                return Err(self.mirror_fail(
                    OP,
                    format!(
                        "the rendered bytes of {} are over the cap or do not match the spec",
                        op.path
                    ),
                ));
            }
            total = total.saturating_add(bytes.len() as u64);
            if total > READ_MAX_TOTAL_BYTES {
                return Err(self.mirror_fail(OP, "the batch exceeds the total size cap"));
            }
        }
        let (home, deploy, coll) = self.apply_roots(OP).await?;
        let staging = self.staging_abs(&home, spec.run_id.as_str())?;
        let lines = work.to_lines();
        let work_sha = sha256_hex(&lines);

        // everything the staging directory holds, built locally first
        let (script_name, script_text, _) = self.script_file();
        let mut files: Vec<(String, Vec<u8>)> = vec![
            (script_name.to_string(), script_text.as_bytes().to_vec()),
            (WORK_FILE.to_string(), lines),
        ];
        for phase in crate::deploy::apply::host::PRERENDERED_PHASES {
            files.push((journal_file(phase), spec.journal_at(phase).to_bytes()));
        }
        files.push((
            record_file(crate::deploy::apply::record::RecordState::Applying),
            spec.record.to_bytes(),
        ));
        if let Some(ledger) = &spec.ledger_new {
            files.push((LEDGER_FILE.to_string(), ledger.clone()));
        }
        // a `.core/` key is staged in the `core/` slot (quick 261102-cef)
        for op in &spec.writes {
            let bytes = rendered_bytes(tree, &op.path).ok_or_else(|| {
                self.mirror_fail(OP, format!("{} is not in the rendered tree", op.path))
            })?;
            let slot = crate::deploy::apply::snapshot_slot(op.path.as_str());
            files.push((slot, bytes.clone()));
        }
        let temp = tempfile::Builder::new()
            .prefix("ign-apply-")
            .tempdir()
            .map_err(|e| {
                self.mirror_fail(OP, format!("cannot create a temp dir ({:?})", e.kind()))
            })?;
        let mut entries: Vec<(String, u64)> = Vec::with_capacity(files.len());
        for (rel, bytes) in &files {
            let target = rel
                .split('/')
                .fold(temp.path().to_path_buf(), |path, part| path.join(part));
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    self.mirror_fail(OP, format!("cannot stage {rel} ({:?})", e.kind()))
                })?;
            }
            std::fs::write(&target, bytes).map_err(|e| {
                self.mirror_fail(OP, format!("cannot stage {rel} ({:?})", e.kind()))
            })?;
            entries.push((rel.clone(), bytes.len() as u64));
        }

        // A stale staging directory of this run (an earlier attempt) is
        // replaced.
        if !self
            .put_tree(OP, &staging, temp.path(), &entries, true)
            .await?
        {
            let unstage = WorkList::for_unstage(spec.run_id.as_str(), &spec.gateway, &spec.mode)
                .map_err(|why| self.mirror_fail(OP, why))?;
            let value = self
                .run_ctl("unstage", &unstage, &[], &coll, &deploy)
                .await?;
            if !self.result_ok(OP, &value)? {
                return Err(self.refusal(OP, &value, None).await);
            }
            if !self
                .put_tree(OP, &staging, temp.path(), &entries, true)
                .await?
            {
                return Err(self.mirror_fail(OP, "a stale staging directory could not be removed"));
            }
        }

        // The upload is checked on the host before the lock is taken.
        let value = self
            .exec_script("verify", &staging, &coll, &deploy, &work_sha, None)
            .await?;
        if !self.result_ok(OP, &value)? {
            return Err(self.refusal(OP, &value, Some(&work)).await);
        }
        self.lists
            .lock()
            .map_err(|_| self.mirror_fail(OP, "the prepared batches are unavailable"))?
            .insert(work_sha.clone(), work);
        Ok(Prepared::new(spec.run_id.clone(), staging, work_sha))
    }

    async fn commit(&self, prepared: &Prepared) -> Result<BatchReport, CoreError> {
        const OP: &str = "commit";
        self.apply_setup(OP)?;
        let (home, deploy, coll) = self.apply_roots(OP).await?;
        let staging = self.staging_abs(&home, prepared.run_id().as_str())?;
        if prepared.staging() != staging {
            return Err(self.mirror_fail(OP, "the prepared batch was staged for a different host"));
        }
        let work = self
            .lists
            .lock()
            .map_err(|_| self.mirror_fail(OP, "the prepared batches are unavailable"))?
            .get(prepared.work_sha256())
            .cloned()
            .ok_or_else(|| {
                self.mirror_fail(
                    OP,
                    "the prepared batch was staged by a different host handle",
                )
            })?;
        let value = self
            .exec_script(
                OP,
                &staging,
                &coll,
                &deploy,
                prepared.work_sha256(),
                work.budget_s,
            )
            .await?;
        if !self.result_ok(OP, &value)? {
            return Err(self.refusal(OP, &value, Some(&work)).await);
        }
        self.batch_report(OP, &value, &work)
    }

    async fn restore(&self, record: &RunRecord) -> Result<BatchReport, CoreError> {
        const OP: &str = "restore";
        let setup = self.apply_setup(OP)?;
        if record.gateway != setup.gateway || record.mode != setup.mode {
            return Err(self.mirror_fail(
                OP,
                "the record names a different gateway or mode than this host",
            ));
        }
        let mut work = WorkList::for_restore(record).map_err(|why| self.mirror_fail(OP, why))?;
        let (_, deploy, coll) = self.apply_roots(OP).await?;
        work.journal_seen = Some(self.journal_of_run(&record.run_id).await?);
        let journal = restoring_journal(record).to_bytes();
        let value = self
            .run_ctl(
                OP,
                &work,
                &[(journal_file(JournalPhase::Restoring), journal)],
                &coll,
                &deploy,
            )
            .await?;
        if !self.result_ok(OP, &value)? {
            return Err(self.refusal(OP, &value, Some(&work)).await);
        }
        self.batch_report(OP, &value, &work)
    }

    async fn fingerprint(
        &self,
        paths: &[String],
    ) -> Result<BTreeMap<String, Option<String>>, CoreError> {
        const OP: &str = "fingerprint";
        let setup = self.apply_setup(OP)?;
        let work = WorkList::for_fingerprint(&setup.gateway, &setup.mode, paths)
            .map_err(|why| self.mirror_fail(OP, why))?;
        let (_, deploy, coll) = self.apply_roots(OP).await?;
        let value = self.run_ctl(OP, &work, &[], &coll, &deploy).await?;
        if !self.result_ok(OP, &value)? {
            if value.get("err").and_then(Value::as_str) == Some("not_regular") {
                let at = value
                    .get("at")
                    .and_then(Value::as_u64)
                    .and_then(|n| usize::try_from(n).ok())
                    .and_then(|n| work.restores.get(n));
                return Err(match at {
                    Some(entry) if entry.path == LEDGER_KEY => {
                        self.mirror_fail(OP, "the ledger is not a regular file")
                    }
                    Some(entry) => {
                        self.mirror_fail(OP, format!("{} is not a regular file", entry.path))
                    }
                    None => self.mirror_fail(OP, "a path is not a regular file"),
                });
            }
            return Err(self.refusal(OP, &value, Some(&work)).await);
        }
        self.fingerprint_hashes(&value, paths)
    }

    async fn finalize(&self, record: &RunRecord) -> Result<(), CoreError> {
        const OP: &str = "finalize";
        let setup = self.apply_setup(OP)?;
        if record.gateway != setup.gateway || record.mode != setup.mode {
            return Err(self.mirror_fail(
                OP,
                "the record names a different gateway or mode than this host",
            ));
        }
        RunId::parse(&record.run_id)?;
        RunRecord::parse("record", &record.to_bytes(), &setup.gateway, &setup.mode)?;
        let seen = self.journal_of_run(&record.run_id).await?;
        let work = WorkList::for_finalize(record, seen).map_err(|why| self.mirror_fail(OP, why))?;
        let (_, deploy, coll) = self.apply_roots(OP).await?;
        let value = self
            .run_ctl(
                OP,
                &work,
                &[(record_file(record.state), record.to_bytes())],
                &coll,
                &deploy,
            )
            .await?;
        if !self.result_ok(OP, &value)? {
            return Err(self.refusal(OP, &value, Some(&work)).await);
        }
        Ok(())
    }

    async fn read_record(&self, run_id: &RunId) -> Result<Option<RunRecord>, CoreError> {
        const OP: &str = "read_record";
        let setup = self.apply_setup(OP)?;
        let location = location_of(
            LedgerRoot::AccountHome,
            &record_rel(&setup.gateway, &setup.mode, run_id.as_str()),
        );
        let invalid = |problem: String| CoreError::DeployRunInvalid {
            run_id: run_id.as_str().to_string(),
            problem: format!("{location}: {problem}"),
        };
        let bytes = self
            .read_home_file(
                &record_rel(&setup.gateway, &setup.mode, run_id.as_str()),
                RECORD_MAX_BYTES,
                "the run record",
                [
                    ("target gateway", setup.gateway.as_str()),
                    ("target mode", setup.mode.as_str()),
                ],
                &invalid,
            )
            .await?;
        let Some(bytes) = bytes else {
            return Ok(None);
        };
        let record = RunRecord::parse(&location, &bytes, &setup.gateway, &setup.mode)?;
        if record.run_id != run_id.as_str() {
            return Err(invalid("the record names a different run".to_string()));
        }
        Ok(Some(record))
    }

    async fn fetch_snapshot(
        &self,
        run_id: &RunId,
        dest: &Path,
    ) -> Result<BTreeMap<String, String>, CoreError> {
        const OP: &str = "fetch_snapshot";
        let setup = self.apply_setup(OP)?;
        let home = self.account_home().await?;
        let mut budget = super::Budget::lenient();
        let found = self
            .descend_from(
                &home,
                &[
                    "ign-deploy",
                    &setup.gateway,
                    &setup.mode,
                    "snapshots",
                    run_id.as_str(),
                ],
                &mut budget,
            )
            .await
            .map_err(|problem| match problem {
                super::Descend::Failed(err) => err,
                super::Descend::Symlink(_) => self.mirror_fail(
                    OP,
                    "a path component of the snapshot is a symlink; symlinks are refused",
                ),
                super::Descend::NotDir(_) => {
                    self.mirror_fail(OP, "a path component of the snapshot is not a directory")
                }
            })?;
        let Some((remote, entry)) = found else {
            return Err(self.mirror_fail(
                OP,
                format!("run {} has no snapshot on this host", run_id.as_str()),
            ));
        };
        if entry.kind != super::EntryKind::Dir {
            return Err(self.mirror_fail(OP, "the snapshot is not a directory"));
        }
        safe_remote_path(&remote)
            .map_err(|why| self.mirror_fail(OP, format!("the snapshot path is unsafe: {why}")))?;
        let out = dest.join("snapshot");
        std::fs::create_dir(&out).map_err(|e| {
            self.mirror_fail(
                OP,
                format!("cannot create the snapshot copy directory ({})", e.kind()),
            )
        })?;
        self.download_snapshot(OP, &remote, &out).await
    }

    async fn discard_interrupted(&self, run_id: &RunId) -> Result<(), CoreError> {
        const OP: &str = "discard";
        let setup = self.apply_setup(OP)?;
        let seen = self.journal_of_run(run_id.as_str()).await?;
        if let SeenJournal::Hash(_) = &seen {
            let location = journal_location(LedgerRoot::AccountHome, &setup.gateway, &setup.mode);
            let bytes = self
                .read_journal(&setup.gateway, &setup.mode)
                .await?
                .ok_or_else(|| self.mirror_fail(OP, "the journal vanished while it was read"))?;
            let journal = Journal::parse(&location, &bytes, &setup.gateway, &setup.mode)?;
            if !journal.phase.before_first_move() {
                return Err(CoreError::DeployRunInvalid {
                    run_id: run_id.as_str().to_string(),
                    problem: "the run may have moved files; restore it instead of discarding it"
                        .to_string(),
                });
            }
        }
        let work = WorkList::for_discard(run_id.as_str(), &setup.gateway, &setup.mode, seen)
            .map_err(|why| self.mirror_fail(OP, why))?;
        let (_, deploy, coll) = self.apply_roots(OP).await?;
        let value = self.run_ctl(OP, &work, &[], &coll, &deploy).await?;
        if !self.result_ok(OP, &value)? {
            return Err(self.refusal(OP, &value, Some(&work)).await);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: &str = "C:\\Users\\svc-ignition-deploy";

    /// The longest `touched` path (in characters) that still passes for `gateway`,
    /// `mode` and a run id of `run_len` characters.
    fn longest_ok(gateway: &str, mode: &str, run_len: usize) -> usize {
        let prefix = format!(
            "{HOME}\\ign-deploy\\{gateway}\\{mode}\\snapshots\\{}\\files\\",
            "r".repeat(run_len)
        )
        .chars()
        .count();
        WINDOWS_SNAPSHOT_PATH_MAX - prefix
    }

    fn rel_of_len(len: usize) -> String {
        // module/type/name/file: 3 separators; the name takes the rest
        let name = "n".repeat(len - "m/t//config.json".len());
        format!("m/t/{name}/config.json")
    }

    #[test]
    fn a_snapshot_path_at_the_limit_passes_and_one_past_it_is_refused_naming_the_path() {
        let ok = longest_ok("gw", "production", 23);
        let at = rel_of_len(ok);
        let past = rel_of_len(ok + 1);
        assert_eq!(at.len(), ok);
        assert!(
            windows_long_path_problems(HOME, "gw", "production", 23, std::slice::from_ref(&at))
                .is_empty(),
            "a path of exactly the limit is reachable"
        );
        let problems =
            windows_long_path_problems(HOME, "gw", "production", 23, &[at.clone(), past.clone()]);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].starts_with(&past), "{problems:?}");
        assert!(problems[0].contains(&WINDOWS_SNAPSHOT_PATH_MAX.to_string()));
        assert!(!problems[0].contains(&at));
    }

    #[test]
    fn the_longer_of_snapshot_and_staging_decides_and_units_are_utf16() {
        // `snapshots` is two characters longer than `staging`, so the snapshot
        // copy is the binding one
        let ok = longest_ok("gw", "production", 23);
        let past = rel_of_len(ok + 1);
        assert_eq!(
            windows_long_path_problems(HOME, "gw", "production", 23, &[past]).len(),
            1
        );
        // an astral character is two UTF-16 units: a path of `ok` characters
        // holding one is `ok + 1` units and is refused
        let mut astral = rel_of_len(ok - 1);
        astral.push('\u{1F600}');
        assert_eq!(astral.chars().count(), ok);
        assert_eq!(astral.encode_utf16().count(), ok + 1);
        assert_eq!(
            windows_long_path_problems(HOME, "gw", "production", 23, &[astral]).len(),
            1
        );
        // a longer gateway name, mode or run id moves the limit down
        let tight = rel_of_len(ok);
        assert!(
            !windows_long_path_problems(
                HOME,
                "gateway-with-a-long-name",
                "production",
                23,
                &[tight]
            )
            .is_empty()
        );
    }

    #[test]
    fn the_ledger_key_is_not_a_collection_path_and_many_refusals_are_counted() {
        assert!(
            windows_long_path_problems(HOME, "gw", "production", 23, &[LEDGER_KEY.to_string()])
                .is_empty()
        );
        let long = rel_of_len(WINDOWS_SNAPSHOT_PATH_MAX);
        let many: Vec<String> = (0..9)
            .map(|i| format!("{}{i}", &long[..long.len() - 1]))
            .collect();
        let problems = windows_long_path_problems(HOME, "gw", "production", 23, &many);
        assert_eq!(problems.len(), 6, "five named and one count: {problems:?}");
        assert_eq!(problems[5], "4 more path(s) are too long");
    }

    /// quick 261102-cef (P7): a `.core/` key is measured below its real
    /// `core\` slot with its collection path, not with its qualified key.
    #[test]
    fn core_key_long_path_is_measured_below_the_core_slot() {
        let ok = longest_ok("gw", "production", 23);
        let tag = |len: usize| {
            let name = "n".repeat(len - "ignition/tag-definition//tags.json".len());
            format!("ignition/tag-definition/{name}/tags.json")
        };
        // `core` is one character shorter than `files`, and the qualifier is
        // not part of the copy's path
        let at = format!(".core/{}", tag(ok + 1));
        assert!(
            windows_long_path_problems(HOME, "gw", "production", 23, &[at]).is_empty(),
            "below the core slot"
        );
        assert_eq!(
            windows_long_path_problems(HOME, "gw", "production", 23, &[tag(ok + 1)]).len(),
            1,
            "the same path below files is one too long"
        );
        let past = format!(".core/{}", tag(ok + 2));
        let problems =
            windows_long_path_problems(HOME, "gw", "production", 23, std::slice::from_ref(&past));
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains(&past), "{problems:?}");
    }

    /// quick 261102-cef (P7): a removed-dir report of a core key counts its
    /// levels on the collection path, from floor 3, and is named by its
    /// `.core/` key; floor 2 is a bare tag key's only.
    #[test]
    fn core_key_removed_dir_report_floor_three() {
        let core = ".core/ignition/tag-definition/default/Deploy/tags.json";
        assert_eq!(
            removed_dir(core, &Value::from(4)).as_deref(),
            Some(".core/ignition/tag-definition/default/Deploy")
        );
        assert_eq!(
            removed_dir(core, &Value::from(3)).as_deref(),
            Some(".core/ignition/tag-definition/default")
        );
        assert_eq!(
            removed_dir(core, &Value::from(2)),
            None,
            "core keeps its type folder"
        );
        assert_eq!(
            removed_dir(core, &Value::from(5)),
            None,
            "not the file itself"
        );
        let bare = "ignition/tag-definition/default/Deploy/tags.json";
        assert_eq!(
            removed_dir(bare, &Value::from(2)).as_deref(),
            Some("ignition/tag-definition")
        );
        assert_eq!(
            removed_dir(
                "ignition/database-translator/X/config.json",
                &Value::from(2)
            ),
            None
        );
    }

    /// quick 261102-cef (P10): each core probe code has a text naming the
    /// folder and the README grant; an unknown type is unknown.
    #[test]
    fn core_key_probe_codes_name_the_folder() {
        for (code, folder) in [
            ("core_missing", "config/resources/core"),
            ("core_symlink", "config/resources/core"),
            ("core_not_dir", "config/resources/core"),
            (
                "core_tags_unwritable:tag-definition",
                "config/resources/core/ignition/tag-definition",
            ),
            (
                "core_tags_unwritable:tag-type-definition",
                "config/resources/core/ignition/tag-type-definition",
            ),
            (
                "core_tags_unsafe:tag-definition",
                "config/resources/core/ignition/tag-definition",
            ),
            (
                "core_tags_unsafe:tag-type-definition",
                "config/resources/core/ignition/tag-type-definition",
            ),
        ] {
            let text = probe_problem(code);
            assert!(text.contains(folder), "{code}: {text}");
            assert!(
                text.contains("README Tags and redundant pairs"),
                "{code}: {text}"
            );
        }
        assert_eq!(
            probe_problem("core_tags_unwritable:tag-group"),
            "the host reported a problem this build does not know"
        );
        assert_eq!(
            probe_problem("core_tags_unsafe:tag-group"),
            "the host reported a problem this build does not know"
        );
    }

    /// D-G1: each gateway-account ACL code has a text naming its cause.
    #[test]
    fn gateway_acl_probe_codes_name_the_cause() {
        for (code, cause) in [
            ("gateway_acl_tools", "no setfacl or getfacl"),
            ("gateway_acl_write", "effective write access"),
            ("gateway_acl_probe", "ACL probe could not be made"),
        ] {
            let text = probe_problem(code);
            assert!(text.contains(cause), "{code}: {text}");
        }
        assert_eq!(
            probe_problem("gateway_acl_other"),
            "the host reported a problem this build does not know"
        );
    }
}
