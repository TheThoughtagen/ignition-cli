//! `targets/<env>.yaml`: where a rendered tree is deployed.
//!
//! A node reaches its host through `ssh` (SF-10) or `local` (D-02), never
//! both; a node with neither can still be read through the config API.
//!
//! The `ssh` block (SF-10) is parsed now so strict parsing does not reject
//! it when Phase 22 starts reading it. Credentials never live here:
//! `profile` names an `ign` profile (its secret chain holds the token) and
//! `key_env` names an environment variable, never a key.

use serde::Deserialize;

use super::component_problem;
use super::exclude::list_problems;
use super::yamlio::{SchemaVersion, strict_parse};
use crate::error::{CoreError, DeployFinding};

/// The parsed `targets/<env>.yaml`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    /// Always 1; any other value is refused by [`SchemaVersion`].
    pub schema_version: SchemaVersion,
    /// Gateway directory name under `gateways/` (render, Phase 21). A single
    /// safe path component.
    pub gateway: String,
    /// Deployment mode directory name under `modes/` (render, Phase 21). A
    /// single safe path component.
    pub mode: String,
    /// The nodes this environment deploys to.
    pub nodes: Nodes,
    /// Tag provider directory names no deploy verb lists, reads, writes or
    /// deletes in this environment (gateway-owned providers such as
    /// `MQTT Engine`). Optional. Unioned with the manifest's list and the
    /// built-in `System` default, and matched case-insensitively; see
    /// [`super::exclude`]. This is what makes a bootstrap pull skip them,
    /// before any manifest exists.
    #[serde(default)]
    pub exclude_tag_providers: Vec<String>,
    /// Tag providers that are module- or gateway-managed in this environment
    /// and so read-only to ign (Phase 26, D-06): no project may own one, and
    /// the gateway-config engine excludes them as it does
    /// `exclude_tag_providers`. Optional, validated with the same entry rules
    /// and matched case-insensitively. A build older than Phase 26 refuses
    /// the key, which fails closed.
    #[serde(default)]
    pub read_only_tag_providers: Vec<String>,
    /// This environment is a disposable rehearsal gateway (Phase 26
    /// hardening): `ign deploy projects --rehearse <ENV>` may delete and
    /// re-create its owned tag providers. Optional, default false; a
    /// rehearsal refuses a target that does not declare it.
    #[serde(default)]
    pub rehearsal: bool,
    /// A tag-owning `ign deploy projects` apply to this environment needs
    /// `--rehearsal <ID>` naming a green rehearsal of the same inputs
    /// (Phase 26 hardening). Optional, default false.
    #[serde(default)]
    pub require_rehearsal: bool,
    /// The branch a partial gateway repository is adopted onto when the git
    /// module's `git.yaml` has no `repo_branch` for the project (Phase 27,
    /// D-13, D-23). Optional. The release must be on that branch of the
    /// remote. A build older than Phase 27 refuses the key, which fails
    /// closed.
    #[serde(default)]
    pub git_branch: Option<String>,
}

/// The nodes of one environment.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Nodes {
    /// The master (or only) gateway node.
    pub master: NodeTarget,
    /// The redundant backup node, when the environment has one.
    #[serde(default)]
    pub backup: Option<NodeTarget>,
}

/// One gateway node (consumed by Phases 22 and 25).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeTarget {
    /// An `ign` profile NAME. The credential stays in the profile's secret
    /// chain.
    pub profile: String,
    /// SSH access for host-level steps (SF-10, decided in Phase 22).
    #[serde(default)]
    pub ssh: Option<Ssh>,
    /// The gateway data directory on the runner's own filesystem (D-02).
    /// Mutually exclusive with `ssh`; selects the local-filesystem transport.
    #[serde(default)]
    pub local: Option<Local>,
    /// The gateway's system name, when the target should pin it (23-07). The
    /// `wrong_target` preflight refuses an apply whose REST gateway name is
    /// not this value. Optional: without it the REST name is still bound to
    /// the host's `systemName`.
    #[serde(default)]
    pub gateway_name: Option<String>,
}

/// Local-filesystem access to a node's gateway data directory (D-02).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Local {
    /// The gateway data directory on the runner's own filesystem; a relative
    /// value resolves against `--repo`.
    pub data_dir: String,
}

/// SSH access to a node's host (SF-10).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ssh {
    /// Host name or address.
    pub host: String,
    /// TCP port; the SSH default applies when absent.
    #[serde(default)]
    pub port: Option<u16>,
    /// Login user.
    pub user: String,
    /// Path to a private key file. Mutually exclusive with `key_env`.
    #[serde(default)]
    pub key_file: Option<String>,
    /// Name of an environment variable holding a key. A NAME, never a key.
    /// Mutually exclusive with `key_file`; neither means agent auth.
    #[serde(default)]
    pub key_env: Option<String>,
    /// Host operating system.
    pub os: TargetOs,
    /// The gateway's data directory on that host.
    pub data_dir: String,
    /// Repo-relative path of the reviewed `known_hosts` file that pins this
    /// host's key (D-01). Required: `ign` passes a copy of it as
    /// `UserKnownHostsFile` with `StrictHostKeyChecking=yes` and never reads
    /// the runner's own `~/.ssh/known_hosts`.
    pub known_hosts: String,
    /// Seconds ssh may take to connect (`ConnectTimeout`); 1..=120, default
    /// [`DEFAULT_CONNECT_TIMEOUT_S`] (D-04).
    #[serde(default)]
    pub connect_timeout_s: Option<u32>,
    /// Seconds one ssh or sftp invocation may run before it is killed;
    /// 1..=3600, default [`DEFAULT_OP_TIMEOUT_S`] (D-04).
    #[serde(default)]
    pub op_timeout_s: Option<u32>,
    /// An optional second login for the read-only paths (`deploy projects
    /// --check`, the `--env` reads of `--rehearse`, `--check --rollback-run`):
    /// an account that can read the gateway's files but not write them. The
    /// writing paths always log in as `user`. Absent, every path logs in as
    /// `user`.
    #[serde(default)]
    pub read: Option<ReadLogin>,
    /// The deploy account's home as sftp spells it, where a read login finds
    /// ign's ledger and records. Never read from the target file (a key of
    /// that name is refused): [`Ssh::for_reading`] sets it from
    /// [`ReadLogin::home`].
    #[serde(skip)]
    pub records_home: Option<String>,
}

/// The read-only login of an SSH node (`nodes.*.ssh.read`).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadLogin {
    /// Login user of the read account.
    pub user: String,
    /// Path to the read account's private key file. Mutually exclusive with
    /// `key_env`.
    #[serde(default)]
    pub key_file: Option<String>,
    /// Name of an environment variable holding the read account's key. A
    /// NAME, never a key. Mutually exclusive with `key_file`; neither means
    /// agent auth.
    #[serde(default)]
    pub key_env: Option<String>,
    /// The deploy account's home directory on the host (the directory `user`'s
    /// sftp session starts in, for example `C:\Users\deploy` or
    /// `/home/deploy`). ign keeps its ledger and release, tag and run records
    /// below it, and a read login reads them there; its own scratch files stay
    /// in the read account's home. Required: the read account has another
    /// home, where no record is.
    pub home: String,
}

impl Ssh {
    /// This block with the read login in place of the main one, for a
    /// read-only path: `user` and the key become the read login's, and
    /// [`records_home`](Self::records_home) its `home`. A block without a
    /// read login is returned unchanged.
    pub fn for_reading(&self) -> Ssh {
        let Some(read) = &self.read else {
            return self.clone();
        };
        Ssh {
            user: read.user.clone(),
            key_file: read.key_file.clone(),
            key_env: read.key_env.clone(),
            read: None,
            records_home: Some(read.home.clone()),
            ..self.clone()
        }
    }
}

impl NodeTarget {
    /// This node with its ssh block's read login in place (see
    /// [`Ssh::for_reading`]).
    pub fn for_reading(&self) -> NodeTarget {
        NodeTarget {
            ssh: self.ssh.as_ref().map(Ssh::for_reading),
            ..self.clone()
        }
    }
}

/// Default `ssh.connect_timeout_s`. Kept at 10 by OQ5-4: the largest of 60
/// measured sftp sessions (runs A and B, 22-LIVE-CAPTURES.md) took 3.0 s.
pub const DEFAULT_CONNECT_TIMEOUT_S: u32 = 10;
/// Default `ssh.op_timeout_s`: 1050 s. OQ5-4 (22-LIVE-CAPTURES.md): at least
/// three times the larger of the read p95 and the commit p95 over both OQ5
/// runs (348.2 s, a 152-file commit), rounded up to 30 s. It was 120 s, which
/// a measured 152-file commit (234 to 348 s) and read (155 to 221 s) both
/// exceeded.
pub const DEFAULT_OP_TIMEOUT_S: u32 = 1050;
/// Accepted `ssh.connect_timeout_s` range.
pub const CONNECT_TIMEOUT_RANGE_S: std::ops::RangeInclusive<u32> = 1..=120;
/// Accepted `ssh.op_timeout_s` range.
pub const OP_TIMEOUT_RANGE_S: std::ops::RangeInclusive<u32> = 1..=3600;

/// Host operating system of an SSH node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TargetOs {
    /// A Windows host.
    Windows,
    /// A Linux host.
    Linux,
}

/// Whether the target is a redundant pair: it declares `nodes.backup`.
///
/// The one routing signal of quick 261102-cef (A2, D1): on a pair, the
/// `tag-definition` and `tag-type-definition` units are written into `core`
/// ([`super::layout::route`]), because Ignition 8.3.6 never syncs those types
/// from a mode collection (debug deploy-tag-redundancy-sync); a standalone
/// target keeps them in the mode collection. Plan, apply and verify all
/// derive it with [`Redundancy::of`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Redundancy {
    /// No `nodes.backup`.
    Standalone,
    /// `nodes.backup` is declared.
    Pair,
}

impl Redundancy {
    /// The redundancy `target` declares.
    pub fn of(target: &Target) -> Self {
        if target.nodes.backup.is_some() {
            Redundancy::Pair
        } else {
            Redundancy::Standalone
        }
    }
}

impl Target {
    /// This target with every node's read login in place, for a read-only
    /// path (see [`Ssh::for_reading`]). Writing paths use the target as parsed.
    pub fn for_reading(&self) -> Target {
        Target {
            nodes: Nodes {
                master: self.nodes.master.for_reading(),
                backup: self.nodes.backup.as_ref().map(NodeTarget::for_reading),
            },
            ..self.clone()
        }
    }

    /// Parse and validate `bytes` (labelled `file` in errors).
    pub fn parse(file: &str, bytes: &[u8]) -> Result<Target, CoreError> {
        let target: Target = strict_parse(file, bytes)?;
        target.validate(file)?;
        Ok(target)
    }

    fn validate(&self, file: &str) -> Result<(), CoreError> {
        let mut findings = Vec::new();
        let mut push = |message: String| {
            findings.push(DeployFinding {
                file: file.to_string(),
                line: None,
                column: None,
                message,
            });
        };

        for (field, value) in [("gateway", &self.gateway), ("mode", &self.mode)] {
            if let Some(why) = component_problem(value) {
                push(format!("{field} {value:?}: {why}"));
            }
        }
        for problem in list_problems("exclude_tag_providers", &self.exclude_tag_providers)
            .into_iter()
            .chain(list_problems(
                "read_only_tag_providers",
                &self.read_only_tag_providers,
            ))
        {
            push(problem);
        }
        // `core` and `local` are collections the gateway reserves. The write
        // half refuses them (`mirror_mode_problem`); the read half would take
        // `core` for the mode layer, or find `local` empty over sftp.
        if self.mode == "core" || self.mode == "local" {
            push(format!(
                "mode {:?}: names a collection the gateway reserves",
                self.mode
            ));
        }
        // `projects` is not a gateway collection: it is the directory below
        // `ign-deploy/<gateway>/` that holds the project release records
        // (V5), so a mode collection of that name would share its path.
        if self.mode == "projects" {
            push(format!(
                "mode {:?}: names a directory this tool reserves for project release records",
                self.mode
            ));
        }
        // `tag-providers` is the sibling directory that holds the per-provider
        // tag records (26-06): a mode of that name would put its ledger,
        // staging and snapshots among them.
        if self.mode == super::ledger::TAG_RECORDS_DIR {
            push(format!(
                "mode {:?}: names a directory this tool reserves for tag records",
                self.mode
            ));
        }
        // The adoption branch becomes a ref and a config subsection of a
        // gateway repo (T-27-38): the finding names the key, never the value.
        if let Some(branch) = &self.git_branch
            && let Some(why) = super::git_state::branch_name_problem(branch)
        {
            push(format!("git_branch: {why}"));
        }
        let backup = self.nodes.backup.as_ref().map(|n| ("nodes.backup", n));
        for (label, node) in std::iter::once(("nodes.master", &self.nodes.master)).chain(backup) {
            if node.profile.is_empty() {
                push(format!("{label}.profile: must not be empty"));
            }
            if node.ssh.is_some() && node.local.is_some() {
                push(format!("{label}: set ssh or local, not both"));
            }
            if let Some(local) = &node.local
                && local.data_dir.is_empty()
            {
                push(format!("{label}.local.data_dir: must not be empty"));
            }
            if let Some(name) = &node.gateway_name {
                if name.trim().is_empty() {
                    push(format!("{label}.gateway_name: must not be empty"));
                } else if name.chars().any(char::is_control) {
                    push(format!(
                        "{label}.gateway_name: must not contain control characters"
                    ));
                }
            }
            let Some(ssh) = &node.ssh else { continue };
            for (field, value) in [
                ("host", &ssh.host),
                ("user", &ssh.user),
                ("data_dir", &ssh.data_dir),
            ] {
                if value.is_empty() {
                    push(format!("{label}.ssh.{field}: must not be empty"));
                }
            }
            if ssh.key_file.is_some() && ssh.key_env.is_some() {
                push(format!(
                    "{label}.ssh: set key_file or key_env, not both (neither means agent auth)"
                ));
            }
            // host and user become ssh argv: a leading `-` would be read as an
            // option (`-oProxyCommand=...`), whitespace and control characters
            // split or smuggle arguments, and `@` in user or host moves the
            // user@host boundary (T-22-17).
            for (field, value) in [("host", &ssh.host), ("user", &ssh.user)] {
                for why in argv_name_problems(value) {
                    push(format!("{label}.ssh.{field}: {why}"));
                }
            }
            if let Some(read) = &ssh.read {
                read_login_problems(label, ssh.os, read, &mut push);
            }
            if let Some(problem) = known_hosts_problem(&ssh.known_hosts) {
                push(format!("{label}.ssh.known_hosts: {problem}"));
            }
            if let Some(n) = ssh.connect_timeout_s
                && !CONNECT_TIMEOUT_RANGE_S.contains(&n)
            {
                push(format!(
                    "{label}.ssh.connect_timeout_s: {n} is outside {}..={} seconds",
                    CONNECT_TIMEOUT_RANGE_S.start(),
                    CONNECT_TIMEOUT_RANGE_S.end()
                ));
            }
            if let Some(n) = ssh.op_timeout_s
                && !OP_TIMEOUT_RANGE_S.contains(&n)
            {
                push(format!(
                    "{label}.ssh.op_timeout_s: {n} is outside {}..={} seconds",
                    OP_TIMEOUT_RANGE_S.start(),
                    OP_TIMEOUT_RANGE_S.end()
                ));
            }
        }

        // The two nodes of a pair are two gateways (WR-05). Nothing else
        // stops a copy-paste target from naming one gateway twice, and then
        // `deploy verify --node backup` reads the master as the backup and
        // can report a converged pair. The profile's URL is only known once
        // the profile resolves, after this check; the profile name and the
        // location of the data directory are what a target file states.
        if let Some(backup) = &self.nodes.backup {
            let master = &self.nodes.master;
            if !backup.profile.is_empty() && backup.profile == master.profile {
                push(
                    "nodes.backup.profile: names the same profile as nodes.master.profile"
                        .to_string(),
                );
            }
            // Only a node with exactly one transport is compared; a node that
            // sets both is already refused above.
            match (&master.local, &master.ssh, &backup.local, &backup.ssh) {
                (Some(m), None, Some(b), None)
                    if !m.data_dir.is_empty() && m.data_dir == b.data_dir =>
                {
                    push(
                        "nodes.backup.local.data_dir: is the same data directory as nodes.master.local.data_dir"
                            .to_string(),
                    );
                }
                (None, Some(m), None, Some(b))
                    if !m.host.is_empty()
                        && m.host == b.host
                        && m.port.unwrap_or(22) == b.port.unwrap_or(22)
                        && m.data_dir == b.data_dir =>
                {
                    push(
                        "nodes.backup.ssh: is the same host, port and data_dir as nodes.master.ssh"
                            .to_string(),
                    );
                }
                _ => {}
            }
            // The read login is both ssh nodes' or neither's: with one, a
            // read-only path would log in to one node as the read user and to
            // the other as the deploy user. A local node has no login.
            if let (Some(m), Some(b)) = (&master.ssh, &backup.ssh) {
                match (m.read.is_some(), b.read.is_some()) {
                    (true, false) => push(
                        "nodes.backup.ssh.read: nodes.master.ssh declares a read login, so the backup must declare one too (both nodes or neither)"
                            .to_string(),
                    ),
                    (false, true) => push(
                        "nodes.master.ssh.read: nodes.backup.ssh declares a read login, so the master must declare one too (both nodes or neither)"
                            .to_string(),
                    ),
                    _ => {}
                }
            }
        }

        // A rehearsal gateway (Phase 26 hardening) is one disposable node
        // that names itself, so the rehearsal can prove it is that gateway
        // before it wipes a provider there; it never needs a rehearsal of
        // its own.
        if self.rehearsal {
            if self.nodes.backup.is_some() {
                push("rehearsal: a rehearsal target has one node; drop nodes.backup".to_string());
            }
            if self.nodes.master.gateway_name.is_none() {
                push(
                    "rehearsal: a rehearsal target declares nodes.master.gateway_name".to_string(),
                );
            }
            if self.require_rehearsal {
                push("require_rehearsal: a rehearsal target cannot require one".to_string());
            }
        }

        if findings.is_empty() {
            Ok(())
        } else {
            Err(CoreError::deploy_findings(findings))
        }
    }
}

/// Why a user name cannot ride ssh argv, or `None`: a leading `-` would be
/// read as an option (`-oProxyCommand=...`), whitespace and control characters
/// split or smuggle arguments, and `@` moves the user@host boundary (T-22-17).
fn argv_name_problems(value: &str) -> Vec<&'static str> {
    let mut out = Vec::new();
    if value.starts_with('-') {
        out.push("must not start with `-` (it would be read as an ssh option)");
    }
    if value.chars().any(|c| c.is_whitespace() || c.is_control()) {
        out.push("must not contain whitespace or control characters");
    }
    if value.contains('@') {
        out.push("must not contain `@`");
    }
    out
}

/// The findings of one node's `ssh.read` block, pushed as `<label>.ssh.read...`.
fn read_login_problems(label: &str, os: TargetOs, read: &ReadLogin, push: &mut impl FnMut(String)) {
    if read.user.is_empty() {
        push(format!("{label}.ssh.read.user: must not be empty"));
    }
    for why in argv_name_problems(&read.user) {
        push(format!("{label}.ssh.read.user: {why}"));
    }
    if read.key_file.is_some() && read.key_env.is_some() {
        push(format!(
            "{label}.ssh.read: set key_file or key_env, not both (neither means agent auth)"
        ));
    }
    let home = match os {
        TargetOs::Windows => super::transport::sftp::windows_sftp_root(&read.home),
        TargetOs::Linux => super::transport::sftp::posix_root(&read.home),
    };
    if let Err(why) = home {
        push(format!("{label}.ssh.read.home: {why}"));
    }
}

/// Why `path` is not a usable repo-relative `known_hosts` path, or `None`.
///
/// It must be relative (no leading `/`, no drive prefix, no backslash) and
/// every `/` component must pass [`component_problem`], so `..`, an empty
/// component and a dot-leading name are all refused.
fn known_hosts_problem(path: &str) -> Option<String> {
    if path.is_empty() {
        return Some("must not be empty".to_string());
    }
    if path.starts_with('/') {
        return Some("must be relative to the repo root, not absolute".to_string());
    }
    if path.contains('\\') {
        return Some("must use `/` separators, not `\\`".to_string());
    }
    if path.as_bytes().get(1) == Some(&b':') {
        return Some("must be relative to the repo root, not a drive path".to_string());
    }
    for part in path.split('/') {
        if let Some(why) = component_problem(part) {
            return Some(format!("component {part:?} {why}"));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn findings(e: CoreError) -> Vec<DeployFinding> {
        match e {
            CoreError::DeployTreeInvalid(d) => d.findings,
            other => panic!("expected deploy_tree_invalid, got {other}"),
        }
    }

    #[test]
    fn full_target_parses() {
        let yaml = "schema_version: 1\ngateway: plant-a\nmode: prod\nnodes:\n  master:\n    profile: plant-a-master\n    ssh:\n      host: 192.0.2.5\n      port: 2222\n      user: svc\n      key_file: /keys/id_ed25519\n      os: windows\n      data_dir: 'C:\\Program Files\\Inductive Automation\\Ignition\\data'\n      known_hosts: ssh/plant-a.known_hosts\n  backup:\n    profile: plant-a-backup\n    ssh:\n      host: 192.0.2.6\n      user: svc\n      key_env: PLANT_A_KEY\n      os: linux\n      data_dir: /usr/local/bin/ignition/data\n      known_hosts: ssh/plant-a.known_hosts\n";
        let t = Target::parse("targets/prod.yaml", yaml.as_bytes()).expect("parses");
        assert_eq!((t.gateway.as_str(), t.mode.as_str()), ("plant-a", "prod"));
        let master = t.nodes.master.ssh.expect("master ssh");
        assert_eq!(master.port, Some(2222));
        assert_eq!(master.os, TargetOs::Windows);
        assert_eq!(master.key_file.as_deref(), Some("/keys/id_ed25519"));
        assert!(master.data_dir.starts_with("C:\\"));
        let backup = t.nodes.backup.expect("backup");
        assert_eq!(backup.profile, "plant-a-backup");
        let bssh = backup.ssh.expect("backup ssh");
        assert_eq!((bssh.os, bssh.port), (TargetOs::Linux, None));
        assert_eq!(bssh.key_env.as_deref(), Some("PLANT_A_KEY"));
    }

    #[test]
    fn reserved_collection_modes_are_refused() {
        // WR-02: `core` and `local` are collections the gateway reserves; a
        // plan, pull or verify of them would read the wrong collection.
        // `projects` is the directory `deploy projects` keeps its release
        // records in (`ign-deploy/<gateway>/projects/`), so a mode collection
        // of that name would share the path (T-25-30). `tag-providers` holds
        // the tag records the same way (26-06).
        for mode in ["core", "local", "projects", "tag-providers"] {
            let yaml = format!(
                "schema_version: 1\ngateway: g\nmode: {mode}\nnodes:\n  master:\n    profile: p\n"
            );
            let all: Vec<String> =
                findings(Target::parse("targets/x.yaml", yaml.as_bytes()).expect_err(mode))
                    .into_iter()
                    .map(|f| f.message)
                    .collect();
            assert_eq!(all.len(), 1, "{all:?}");
            assert!(
                all[0].contains(mode) && all[0].contains("reserves"),
                "{all:?}"
            );
        }
    }

    /// `rehearsal` and `require_rehearsal` are optional and default false; a
    /// rehearsal target is one node that declares its gateway name and does
    /// not require a rehearsal itself.
    #[test]
    fn rehearsal_keys_parse_and_shape_a_rehearsal_target() {
        let base = "schema_version: 1\ngateway: g\nmode: dev\nnodes:\n  master:\n    profile: p\n";
        let t = Target::parse("targets/x.yaml", base.as_bytes()).expect("parses");
        assert!(!t.rehearsal && !t.require_rehearsal);
        let t = Target::parse(
            "targets/x.yaml",
            format!("{base}require_rehearsal: true\n").as_bytes(),
        )
        .expect("parses");
        assert!(t.require_rehearsal);
        let named = "schema_version: 1\ngateway: g\nmode: dev\nrehearsal: true\nnodes:\n  master:\n    profile: p\n    gateway_name: rig\n";
        assert!(
            Target::parse("targets/x.yaml", named.as_bytes())
                .expect("parses")
                .rehearsal
        );
        for (yaml, needle) in [
            (format!("{base}rehearsal: true\n"), "gateway_name"),
            (
                format!("{named}  backup:\n    profile: q\n"),
                "drop nodes.backup",
            ),
            (
                format!("{named}require_rehearsal: true\n"),
                "cannot require one",
            ),
        ] {
            let all: Vec<String> =
                findings(Target::parse("targets/x.yaml", yaml.as_bytes()).expect_err(needle))
                    .into_iter()
                    .map(|f| f.message)
                    .collect();
            assert!(all.iter().any(|m| m.contains(needle)), "{all:?}");
        }
    }

    #[test]
    fn target_git_branch_valid() {
        let base = "schema_version: 1\ngateway: g\nmode: dev\nnodes:\n  master:\n    profile: p\n";
        let t = Target::parse("targets/x.yaml", base.as_bytes()).expect("parses");
        assert_eq!(t.git_branch, None);
        for ok in ["production", "release/1.2", "main"] {
            let yaml = format!("{base}git_branch: {ok}\n");
            let t = Target::parse("targets/x.yaml", yaml.as_bytes()).expect(ok);
            assert_eq!(t.git_branch.as_deref(), Some(ok));
        }
    }

    #[test]
    fn target_git_branch_invalid() {
        let base = "schema_version: 1\ngateway: g\nmode: dev\nnodes:\n  master:\n    profile: p\n";
        for bad in [
            "'..'", "'-x'", "'x.lock'", "'x/'", "''", "'a b'", "'a..b'", "'/x'",
        ] {
            let yaml = format!("{base}git_branch: {bad}\n");
            let all: Vec<String> =
                findings(Target::parse("targets/x.yaml", yaml.as_bytes()).expect_err(bad))
                    .into_iter()
                    .map(|f| f.message)
                    .collect();
            assert_eq!(all.len(), 1, "{bad}: {all:?}");
            assert!(all[0].starts_with("git_branch:"), "{all:?}");
            // The finding names the key, never the value.
            let value = bad.trim_matches('\'');
            if value.len() > 2 {
                assert!(!all[0].contains(value), "{all:?}");
            }
        }
    }

    #[test]
    fn minimal_target_parses() {
        let t = Target::parse(
            "targets/dev.yaml",
            b"schema_version: 1\ngateway: g\nmode: dev\nnodes:\n  master:\n    profile: dev\n",
        )
        .expect("parses");
        assert_eq!(t.nodes.backup, None);
        assert_eq!(t.nodes.master.ssh, None);
        assert_eq!(t.nodes.master.local, None);
    }

    #[test]
    fn local_node_parses() {
        let yaml = "schema_version: 1\ngateway: g\nmode: dev\nnodes:\n  master:\n    profile: dev\n    local:\n      data_dir: /var/ignition/data\n";
        let t = Target::parse("targets/dev.yaml", yaml.as_bytes()).expect("parses");
        let local = t.nodes.master.local.expect("local");
        assert_eq!(local.data_dir, "/var/ignition/data");
    }

    #[test]
    fn ssh_and_local_together_are_refused() {
        let yaml = "schema_version: 1\ngateway: g\nmode: m\nnodes:\n  master:\n    profile: p\n    local:\n      data_dir: /d\n  backup:\n    profile: q\n    local:\n      data_dir: /d\n    ssh:\n      host: h\n      user: u\n      os: linux\n      data_dir: /d\n      known_hosts: kh\n";
        let all: Vec<String> =
            findings(Target::parse("targets/x.yaml", yaml.as_bytes()).expect_err("both"))
                .into_iter()
                .map(|f| f.message)
                .collect();
        assert_eq!(all, vec!["nodes.backup: set ssh or local, not both"]);
    }

    fn messages(yaml: &str) -> Vec<String> {
        findings(Target::parse("targets/x.yaml", yaml.as_bytes()).expect_err("refused"))
            .into_iter()
            .map(|f| f.message)
            .collect()
    }

    #[test]
    fn backup_profile_equal_to_master_profile_is_refused() {
        // WR-05: `deploy verify --node backup` would read the master as the
        // backup and could report a converged pair.
        let yaml = "schema_version: 1\ngateway: g\nmode: m\nnodes:\n  master:\n    profile: prod\n  backup:\n    profile: prod\n";
        assert_eq!(
            messages(yaml),
            vec!["nodes.backup.profile: names the same profile as nodes.master.profile"]
        );
        // two different profiles are fine, and so is a master alone
        let ok = "schema_version: 1\ngateway: g\nmode: m\nnodes:\n  master:\n    profile: prod-a\n  backup:\n    profile: prod-b\n";
        Target::parse("targets/x.yaml", ok.as_bytes()).expect("distinct profiles parse");
    }

    #[test]
    fn backup_on_the_masters_data_dir_is_refused() {
        let local = "schema_version: 1\ngateway: g\nmode: m\nnodes:\n  master:\n    profile: a\n    local:\n      data_dir: /d\n  backup:\n    profile: b\n    local:\n      data_dir: /d\n";
        assert_eq!(
            messages(local),
            vec![
                "nodes.backup.local.data_dir: is the same data directory as nodes.master.local.data_dir"
            ]
        );
        let ssh = |backup_host: &str, backup_port: &str, backup_dir: &str| {
            format!(
                "schema_version: 1\ngateway: g\nmode: m\nnodes:\n  master:\n    profile: a\n    ssh:\n      host: h1\n      user: u\n      os: linux\n      data_dir: /d\n      known_hosts: kh\n  backup:\n    profile: b\n    ssh:\n      host: {backup_host}\n      {backup_port}\n      user: u\n      os: linux\n      data_dir: {backup_dir}\n      known_hosts: kh\n"
            )
        };
        assert_eq!(
            messages(&ssh("h1", "port: 22", "/d")),
            vec!["nodes.backup.ssh: is the same host, port and data_dir as nodes.master.ssh"]
        );
        // another host, or another port, is another gateway
        Target::parse("targets/x.yaml", ssh("h2", "port: 22", "/d").as_bytes())
            .expect("other host");
        Target::parse("targets/x.yaml", ssh("h1", "port: 2222", "/d").as_bytes())
            .expect("other port");
        // different data dirs on the same host are a legitimate layout
        Target::parse("targets/x.yaml", ssh("h1", "port: 22", "/d2").as_bytes())
            .expect("other data dir");
    }

    #[test]
    fn empty_local_data_dir_is_refused() {
        let yaml = "schema_version: 1\ngateway: g\nmode: m\nnodes:\n  master:\n    profile: p\n    local:\n      data_dir: ''\n";
        let all: Vec<String> =
            findings(Target::parse("targets/x.yaml", yaml.as_bytes()).expect_err("empty"))
                .into_iter()
                .map(|f| f.message)
                .collect();
        assert_eq!(all, vec!["nodes.master.local.data_dir: must not be empty"]);
    }

    #[test]
    fn target_unknown_ssh_field_is_positioned() {
        let yaml = "schema_version: 1\ngateway: g\nmode: m\nnodes:\n  master:\n    profile: p\n    ssh:\n      host: h\n      user: u\n      os: linux\n      data_dir: /d\n      bogus: 1\n      known_hosts: kh\n";
        let f = findings(Target::parse("targets/x.yaml", yaml.as_bytes()).expect_err("unknown"))
            .remove(0);
        assert_eq!((f.line, f.column), (Some(12), Some(7)));
        assert!(f.message.contains("bogus"), "{}", f.message);
    }

    #[test]
    fn target_os_rejects_unknown() {
        let yaml = "schema_version: 1\ngateway: g\nmode: m\nnodes:\n  master:\n    profile: p\n    ssh:\n      host: h\n      user: u\n      os: macos\n      data_dir: /d\n      known_hosts: kh\n";
        let f =
            findings(Target::parse("targets/x.yaml", yaml.as_bytes()).expect_err("os")).remove(0);
        assert_eq!(f.line, Some(10));
        assert!(f.column.is_some());
        assert!(f.message.contains("unknown variant"), "{}", f.message);
        assert!(!f.message.contains("macos"), "{}", f.message);
        assert!(
            f.message.contains("expected `windows` or `linux`"),
            "{}",
            f.message
        );
    }

    #[test]
    fn target_semantic_findings() {
        let yaml = "schema_version: 1\ngateway: ../x\nmode: .hidden\nnodes:\n  master:\n    profile: ''\n    ssh:\n      host: h\n      user: u\n      key_file: /k\n      key_env: K\n      os: linux\n      data_dir: ''\n      known_hosts: kh\n";
        let found =
            findings(Target::parse("targets/x.yaml", yaml.as_bytes()).expect_err("invalid"));
        let all: Vec<&str> = found.iter().map(|f| f.message.as_str()).collect();
        let has = |needle: &str| all.iter().any(|m| m.contains(needle));
        assert!(has("gateway") && has("path separator"), "{all:?}");
        assert!(has("mode") && has("start with `.`"), "{all:?}");
        assert!(has("nodes.master.profile"), "{all:?}");
        assert!(has("key_file or key_env"), "{all:?}");
        assert!(has("nodes.master.ssh.data_dir"), "{all:?}");
    }

    #[test]
    fn gateway_name_is_optional_and_parses_on_either_node() {
        let none = Target::parse(
            "targets/dev.yaml",
            b"schema_version: 1\ngateway: g\nmode: dev\nnodes:\n  master:\n    profile: dev\n",
        )
        .expect("parses");
        assert_eq!(none.nodes.master.gateway_name, None);

        let yaml = "schema_version: 1\ngateway: g\nmode: dev\nnodes:\n  master:\n    profile: dev\n    gateway_name: plant-a\n  backup:\n    profile: dev2\n    gateway_name: 'plant a backup'\n";
        let t = Target::parse("targets/dev.yaml", yaml.as_bytes()).expect("parses");
        assert_eq!(t.nodes.master.gateway_name.as_deref(), Some("plant-a"));
        assert_eq!(
            t.nodes.backup.expect("backup").gateway_name.as_deref(),
            Some("plant a backup")
        );
    }

    #[test]
    fn gateway_name_empty_or_with_control_characters_is_refused() {
        for (value, label) in [
            ("''", "nodes.master.gateway_name"),
            ("'   '", "nodes.master.gateway_name"),
            ("\"a\\nb\"", "nodes.master.gateway_name"),
            ("\"a\\u001bb\"", "nodes.master.gateway_name"),
        ] {
            let yaml = format!(
                "schema_version: 1\ngateway: g\nmode: dev\nnodes:\n  master:\n    profile: dev\n    gateway_name: {value}\n"
            );
            let all = messages(&yaml);
            assert!(
                all.iter().any(|m| m.starts_with(&format!("{label}:"))),
                "{value}: {all:?}"
            );
        }
        let yaml = "schema_version: 1\ngateway: g\nmode: dev\nnodes:\n  master:\n    profile: dev\n  backup:\n    profile: b\n    gateway_name: ''\n";
        assert!(
            messages(yaml)
                .iter()
                .any(|m| m.starts_with("nodes.backup.gateway_name:"))
        );
    }

    fn ssh_yaml(extra: &str) -> String {
        format!(
            "schema_version: 1\ngateway: g\nmode: m\nnodes:\n  master:\n    profile: p\n    ssh:\n      host: h\n      user: u\n      os: linux\n      data_dir: /d\n{extra}"
        )
    }

    #[test]
    fn target_ssh_fields() {
        // known_hosts is required (strict parse error, positioned)
        let f = findings(
            Target::parse("targets/x.yaml", ssh_yaml("").as_bytes()).expect_err("missing"),
        )
        .remove(0);
        assert!(f.message.contains("known_hosts"), "{}", f.message);

        // timeouts default when absent and parse when present
        let t = Target::parse(
            "targets/x.yaml",
            ssh_yaml("      known_hosts: ssh/kh\n").as_bytes(),
        )
        .expect("parses");
        let ssh = t.nodes.master.ssh.expect("ssh");
        assert_eq!((ssh.connect_timeout_s, ssh.op_timeout_s), (None, None));
        assert_eq!(DEFAULT_CONNECT_TIMEOUT_S, 10);
        assert_eq!(DEFAULT_OP_TIMEOUT_S, 1050);
        assert!(OP_TIMEOUT_RANGE_S.contains(&DEFAULT_OP_TIMEOUT_S));
        let t = Target::parse(
            "targets/x.yaml",
            ssh_yaml(
                "      known_hosts: ssh/kh\n      connect_timeout_s: 120\n      op_timeout_s: 1\n",
            )
            .as_bytes(),
        )
        .expect("edges parse");
        let ssh = t.nodes.master.ssh.expect("ssh");
        assert_eq!(
            (ssh.connect_timeout_s, ssh.op_timeout_s),
            (Some(120), Some(1))
        );

        // known_hosts shapes
        for bad in [
            "/etc/ssh/kh",
            "C:/kh",
            "a\\\\b",
            "../kh",
            "a/../kh",
            "a//kh",
            ".hidden/kh",
            "dir/.kh",
            "''",
        ] {
            let all = messages(&ssh_yaml(&format!("      known_hosts: {bad}\n")));
            assert!(
                all.iter()
                    .any(|m| m.starts_with("nodes.master.ssh.known_hosts:")),
                "{bad}: {all:?}"
            );
        }

        // timeouts out of range name the field
        for (field, value) in [
            ("connect_timeout_s", 0),
            ("connect_timeout_s", 121),
            ("op_timeout_s", 0),
            ("op_timeout_s", 3601),
        ] {
            let all = messages(&ssh_yaml(&format!(
                "      known_hosts: kh\n      {field}: {value}\n"
            )));
            assert!(
                all.iter()
                    .any(|m| m.starts_with(&format!("nodes.master.ssh.{field}:"))),
                "{field}={value}: {all:?}"
            );
        }
    }

    #[test]
    fn ssh_host_and_user_cannot_be_read_as_options() {
        let cases = [
            ("host", "-oProxyCommand=x"),
            ("user", "-l"),
            ("user", "a@b"),
            ("host", "'a b'"),
            ("host", "\"a\\tb\""),
            ("user", "'a b'"),
            ("host", "a@b"),
        ];
        for (field, value) in cases {
            let other = if field == "host" {
                "user: u"
            } else {
                "host: h"
            };
            let yaml = format!(
                "schema_version: 1\ngateway: g\nmode: m\nnodes:\n  master:\n    profile: p\n    ssh:\n      {field}: {value}\n      {other}\n      os: linux\n      data_dir: /d\n      known_hosts: kh\n"
            );
            let all = messages(&yaml);
            assert!(
                all.iter()
                    .any(|m| m.starts_with(&format!("nodes.master.ssh.{field}:"))),
                "{field}={value}: {all:?}"
            );
        }
    }

    /// I3: `nodes.*.ssh.read` is an optional second login. It parses on
    /// either node with a key file, a key variable or neither, and the parsed
    /// target keeps the main login; [`Target::for_reading`] swaps it in.
    #[test]
    fn ssh_read_login_parses_and_is_swapped_in_for_reading() {
        let yaml = "schema_version: 1\ngateway: g\nmode: m\nnodes:\n  master:\n    profile: a\n    ssh:\n      host: h1\n      user: deploy\n      key_env: DEPLOY_KEY\n      os: windows\n      data_dir: 'C:\\Ignition\\data'\n      known_hosts: kh\n      read:\n        user: reader\n        key_env: READ_KEY\n        home: 'C:\\Users\\deploy'\n  backup:\n    profile: b\n    ssh:\n      host: h2\n      user: deploy\n      key_file: /keys/deploy\n      os: linux\n      data_dir: /opt/ignition/data\n      known_hosts: kh\n      read:\n        user: reader\n        key_file: /keys/reader\n        home: /home/deploy\n";
        let t = Target::parse("targets/x.yaml", yaml.as_bytes()).expect("parses");
        let master = t.nodes.master.ssh.as_ref().expect("ssh");
        assert_eq!(
            (master.user.as_str(), master.key_env.as_deref()),
            ("deploy", Some("DEPLOY_KEY"))
        );
        assert_eq!(master.records_home, None);
        let read = master.read.as_ref().expect("read login");
        assert_eq!(
            (
                read.user.as_str(),
                read.key_env.as_deref(),
                read.key_file.as_deref()
            ),
            ("reader", Some("READ_KEY"), None)
        );

        let r = t.for_reading();
        let rm = r.nodes.master.ssh.as_ref().expect("ssh");
        assert_eq!(
            (
                rm.user.as_str(),
                rm.key_env.as_deref(),
                rm.key_file.as_deref()
            ),
            ("reader", Some("READ_KEY"), None)
        );
        assert_eq!(rm.records_home.as_deref(), Some("C:\\Users\\deploy"));
        assert_eq!(rm.read, None);
        // the rest of the block is the node's own
        assert_eq!((rm.host.as_str(), rm.os), ("h1", TargetOs::Windows));
        let rb = r
            .nodes
            .backup
            .as_ref()
            .and_then(|b| b.ssh.as_ref())
            .expect("backup ssh");
        assert_eq!(
            (
                rb.user.as_str(),
                rb.key_env.as_deref(),
                rb.key_file.as_deref()
            ),
            ("reader", None, Some("/keys/reader"))
        );
        assert_eq!(rb.records_home.as_deref(), Some("/home/deploy"));

        // agent auth: neither key
        let agent = ssh_yaml(
            "      known_hosts: kh\n      read:\n        user: reader\n        home: /home/deploy\n",
        );
        let t = Target::parse("targets/x.yaml", agent.as_bytes()).expect("agent read login");
        let ssh = t.for_reading().nodes.master.ssh.expect("ssh");
        assert_eq!((ssh.key_env, ssh.key_file), (None, None));
    }

    /// Without a read login a read-only path logs in as the main user: the
    /// target is unchanged by [`Target::for_reading`].
    #[test]
    fn ssh_without_read_login_is_unchanged_for_reading() {
        let t = Target::parse(
            "targets/x.yaml",
            ssh_yaml("      known_hosts: kh\n      key_env: DEPLOY_KEY\n").as_bytes(),
        )
        .expect("parses");
        assert_eq!(t.for_reading(), t);
        let local = Target::parse(
            "targets/x.yaml",
            b"schema_version: 1\ngateway: g\nmode: m\nnodes:\n  master:\n    profile: p\n    local:\n      data_dir: /d\n",
        )
        .expect("parses");
        assert_eq!(local.for_reading(), local);
    }

    /// The read login is parsed as strictly as the main one: unknown keys, both
    /// keys, a user that could ride ssh argv as an option, and a home that is
    /// not an absolute path of the node's OS are refused, each naming the
    /// field. `records_home` is never read from the file.
    #[test]
    fn ssh_read_login_bad_shapes_are_refused() {
        let read = |body: &str| ssh_yaml(&format!("      known_hosts: kh\n      read:\n{body}"));
        for (yaml, needle) in [
            (
                read(
                    "        user: r\n        home: /home/d\n        key_file: /k\n        key_env: K\n",
                ),
                "nodes.master.ssh.read: set key_file or key_env, not both",
            ),
            (
                read("        user: ''\n        home: /home/d\n"),
                "nodes.master.ssh.read.user: must not be empty",
            ),
            (
                read("        user: -oProxyCommand=x\n        home: /home/d\n"),
                "nodes.master.ssh.read.user: must not start with `-`",
            ),
            (
                read("        user: a@b\n        home: /home/d\n"),
                "nodes.master.ssh.read.user: must not contain `@`",
            ),
            (
                read("        user: 'a b'\n        home: /home/d\n"),
                "nodes.master.ssh.read.user: must not contain whitespace",
            ),
            (
                read("        user: r\n        home: home/d\n"),
                "nodes.master.ssh.read.home:",
            ),
            (
                read("        user: r\n        home: 'C:\\Users\\d'\n"),
                "nodes.master.ssh.read.home:",
            ),
            (
                read("        user: r\n        home: /home/../etc\n"),
                "nodes.master.ssh.read.home:",
            ),
        ] {
            let all = messages(&yaml);
            assert!(
                all.iter().any(|m| m.starts_with(needle)),
                "{needle}: {all:?}"
            );
        }
        // strict serde: an unknown key, a missing home and a file-set
        // records_home are positioned parse errors
        for (yaml, needle) in [
            (
                read("        user: r\n        home: /home/d\n        password: x\n"),
                "password",
            ),
            (read("        user: r\n"), "home"),
            (
                ssh_yaml("      known_hosts: kh\n      records_home: /home/d\n"),
                "records_home",
            ),
        ] {
            let f = findings(Target::parse("targets/x.yaml", yaml.as_bytes()).expect_err(needle))
                .remove(0);
            // a missing key has no position of its own; an unknown one does
            assert_eq!(f.line.is_some(), needle != "home", "{needle}: {f:?}");
            assert!(f.message.contains(needle), "{needle}: {}", f.message);
        }
        // a Windows node takes a drive path
        let win = "schema_version: 1\ngateway: g\nmode: m\nnodes:\n  master:\n    profile: p\n    ssh:\n      host: h\n      user: u\n      os: windows\n      data_dir: 'C:\\d'\n      known_hosts: kh\n      read:\n        user: r\n        home: /home/d\n";
        assert!(
            messages(win)
                .iter()
                .any(|m| m.starts_with("nodes.master.ssh.read.home:"))
        );
    }

    /// A pair of ssh nodes declares a read login on both nodes or on
    /// neither: with one, a read-only path would log in to one node as the
    /// read user and to the other as the deploy user. A single node and a
    /// local node are not affected.
    #[test]
    fn ssh_read_login_on_one_node_of_a_pair_is_refused() {
        let node = |name: &str, profile: &str, host: &str, read: bool| {
            let read = if read {
                "      read:\n        user: reader\n        home: /home/deploy\n"
            } else {
                ""
            };
            format!(
                "  {name}:\n    profile: {profile}\n    ssh:\n      host: {host}\n      user: deploy\n      os: linux\n      data_dir: /d\n      known_hosts: kh\n{read}"
            )
        };
        let pair = |master: bool, backup: bool| {
            format!(
                "schema_version: 1\ngateway: g\nmode: m\nnodes:\n{}{}",
                node("master", "a", "h1", master),
                node("backup", "b", "h2", backup)
            )
        };
        for (master, backup, needle) in [
            (true, false, "nodes.backup.ssh.read:"),
            (false, true, "nodes.master.ssh.read:"),
        ] {
            let all = messages(&pair(master, backup));
            assert!(
                all.iter()
                    .any(|m| m.starts_with(needle) && m.contains("both nodes or neither")),
                "{master} {backup}: {all:?}"
            );
        }
        for (master, backup) in [(true, true), (false, false)] {
            Target::parse("targets/x.yaml", pair(master, backup).as_bytes())
                .unwrap_or_else(|e| panic!("{master} {backup}: {e}"));
        }
        let single = format!(
            "schema_version: 1\ngateway: g\nmode: m\nnodes:\n{}",
            node("master", "a", "h1", true)
        );
        Target::parse("targets/x.yaml", single.as_bytes()).expect("a single node");
        let local_backup = format!(
            "schema_version: 1\ngateway: g\nmode: m\nnodes:\n{}  backup:\n    profile: b\n    local:\n      data_dir: /d2\n",
            node("master", "a", "h1", true)
        );
        Target::parse("targets/x.yaml", local_backup.as_bytes()).expect("a local backup");
    }

    /// The bad `exclude_tag_providers` entries of P1 and P2, each with the
    /// index the finding names and a word of its reason.
    const BAD_EXCLUDE_LISTS: [(&str, usize, &str); 6] = [
        ("[\"\"]", 0, "empty"),
        ("[\"   \"]", 0, "blank"),
        ("[\" MQTT Engine\"]", 0, "whitespace"),
        ("[\"a/b\"]", 0, "separator"),
        ("[\".x\"]", 0, "`.`"),
        ("[\"MQTT Engine\", \"mqtt engine\"]", 1, "duplicate"),
    ];

    #[test]
    fn exclude_tag_providers_is_optional_and_parses() {
        let base =
            "schema_version: 1\ngateway: g\nmode: dev\nnodes:\n  master:\n    profile: dev\n";
        let t = Target::parse("targets/dev.yaml", base.as_bytes()).expect("absent");
        assert!(t.exclude_tag_providers.is_empty());
        let yaml = format!("{base}exclude_tag_providers: [\"MQTT Engine\"]\n");
        let t = Target::parse("targets/dev.yaml", yaml.as_bytes()).expect("listed");
        assert_eq!(t.exclude_tag_providers, ["MQTT Engine"]);
    }

    #[test]
    fn exclude_tag_providers_bad_entries_are_refused() {
        for (list, index, why) in BAD_EXCLUDE_LISTS {
            let yaml = format!(
                "schema_version: 1\ngateway: g\nmode: dev\nnodes:\n  master:\n    profile: dev\nexclude_tag_providers: {list}\n"
            );
            let all = messages(&yaml);
            assert_eq!(all.len(), 1, "{list}: {all:?}");
            assert!(
                all[0].starts_with(&format!("exclude_tag_providers[{index}] "))
                    && all[0].contains(why),
                "{list}: {all:?}"
            );
        }
    }

    /// 26-05 (D-06): `read_only_tag_providers` is optional, parses as a list
    /// and is validated with the `exclude_tag_providers` entry rules.
    #[test]
    fn read_only_tag_providers_is_optional_and_parses() {
        let base =
            "schema_version: 1\ngateway: g\nmode: dev\nnodes:\n  master:\n    profile: dev\n";
        let t = Target::parse("targets/dev.yaml", base.as_bytes()).expect("absent");
        assert!(t.read_only_tag_providers.is_empty());
        let yaml =
            format!("{base}read_only_tag_providers: [\"Broker Transmission\", EdgeGateway01]\n");
        let t = Target::parse("targets/dev.yaml", yaml.as_bytes()).expect("listed");
        assert_eq!(
            t.read_only_tag_providers,
            ["Broker Transmission", "EdgeGateway01"]
        );
    }

    #[test]
    fn read_only_tag_providers_bad_entries_are_refused() {
        for (list, index, why) in BAD_EXCLUDE_LISTS {
            let yaml = format!(
                "schema_version: 1\ngateway: g\nmode: dev\nnodes:\n  master:\n    profile: dev\nread_only_tag_providers: {list}\n"
            );
            let all = messages(&yaml);
            assert_eq!(all.len(), 1, "{list}: {all:?}");
            assert!(
                all[0].starts_with(&format!("read_only_tag_providers[{index}] "))
                    && all[0].contains(why),
                "{list}: {all:?}"
            );
        }
    }

    #[test]
    fn exclude_tag_provider_misspelled_key_is_refused() {
        let yaml = "schema_version: 1\ngateway: g\nmode: dev\nnodes:\n  master:\n    profile: dev\nexclude_tag_provider: [x]\n";
        let f = findings(Target::parse("targets/x.yaml", yaml.as_bytes()).expect_err("unknown"))
            .remove(0);
        assert_eq!(f.line, Some(7));
        assert!(f.message.contains("exclude_tag_provider"), "{}", f.message);
    }
}
