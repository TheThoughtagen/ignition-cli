//! Which live project files and tags match neither of two releases.
//!
//! A live file or tag that equals the previous release or the new one is fine:
//! the gateway holds the old release, or already holds the new one. One that
//! equals neither is content no release holds, and a deploy would overwrite
//! it. The rules:
//!
//! - **Files.** A gateway-only file is drift. A file a release holds and the
//!   gateway lacks is not.
//! - **Tags.** A live tag neither release holds belongs to someone else and is
//!   not drift. A tag a release holds is compared in configuration only, as
//!   the deploy plan compares it ([`config_diff`]): a runtime value never
//!   counts, while a UDT definition's member default below `_types_/` does.
//!
//! Every result names paths, never content. The comparisons are pure: digests
//! and nodes in, paths out. [`read_release_tree`] is the one function here that
//! reads git: it gets the previous release's digest and nodes out of the
//! operator's checkout. [`DriftCheck`] is the gate `deploy projects` runs: it
//! reads the previous release only when that can change the answer, and refuses
//! unless `--allow-release-drift <REASON>` was given.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::Serialize;
use serde_json::Value;

use super::git_remote::{GitDir, HostGit, host_failure};
use super::native_tags::{NativeNode, NativeProvider, TAGS_DIR, encode_fs_name, read_provider};
use super::project_artifact::{CanonicalDigest, build_artifact};
use super::projects::ReleaseRecord;
use super::tag_canon::config_diff;
use super::tag_plan::TagPlan;
use crate::actions::deploy_projects::capped;
use crate::error::CoreError;

/// The live member keys whose content equals neither release's, byte-sorted.
pub fn drifted_files(
    live: &CanonicalDigest,
    previous: &CanonicalDigest,
    new: &CanonicalDigest,
) -> Vec<String> {
    live.members
        .iter()
        .filter(|(key, hash)| {
            previous.members.get(*key) != Some(*hash) && new.members.get(*key) != Some(*hash)
        })
        .map(|(key, _)| key.clone())
        .collect()
}

/// The live tags, as `<provider>/<path>`, that a release holds and whose
/// configuration equals neither release's, byte-sorted.
///
/// `live` is keyed by provider name, then by node path, as
/// [`super::tag_canon::flatten_export`] returns it.
pub fn drifted_tags(
    live: &BTreeMap<String, BTreeMap<String, Value>>,
    previous: &[NativeProvider],
    new: &[NativeProvider],
) -> Vec<String> {
    let mut drifted = Vec::new();
    for (provider, nodes) in live {
        let before = previous.iter().find(|p| &p.name == provider);
        let after = new.iter().find(|p| &p.name == provider);
        for (path, live_node) in nodes {
            let before = before.and_then(|p| p.nodes.get(path));
            let after = after.and_then(|p| p.nodes.get(path));
            let in_a_release = before.is_some() || after.is_some();
            if in_a_release
                && !node_matches(before, live_node, path)
                && !node_matches(after, live_node, path)
            {
                drifted.push(format!("{provider}/{path}"));
            }
        }
    }
    drifted.sort();
    drifted
}

/// Whether the live node at provider-relative `path` equals the release's
/// node in configuration ([`config_diff`], the deploy plan's own comparison).
/// `false` when the release holds no such node.
pub fn node_matches(release: Option<&NativeNode>, live: &Value, path: &str) -> bool {
    release.is_some_and(|node| config_diff(&node.json, live, path).is_empty())
}

/// A release as its git tag holds it.
#[derive(Debug, Clone)]
pub struct ReleaseTree {
    /// The release tag.
    pub release: String,
    /// The canonical digest of the project files at the tag.
    pub digest: CanonicalDigest,
    /// The owned providers at the tag, in the order asked for.
    pub providers: Vec<NativeProvider>,
}

/// What reading a release's tag found.
#[derive(Debug, Clone)]
pub enum TreeRead {
    /// The tag's files and providers.
    Read(ReleaseTree),
    /// The checkout has no such tag.
    TagMissing,
}

/// Read the project files and `providers` of the commit `tag` names in the
/// checkout `repo`.
///
/// `repo` may be a subdirectory of its git repository (a CI `repo-dir`):
/// only the tag's tree at that path is read. It is materialised into a temp
/// dir from git's objects, so the checkout's HEAD, index and work tree are
/// untouched. A tag that holds no directory at that path holds no project
/// (`deploy_tree_invalid`). A provider the tag has no `tags/<P>/` directory
/// for is empty: the release may predate it. Any other failure, a legacy
/// single-file provider included, is returned.
pub async fn read_release_tree(
    git: &HostGit,
    repo: &Path,
    tag: &str,
    providers: &[String],
) -> Result<TreeRead, CoreError> {
    let Some(commit) = git.release_commit(repo, tag).await? else {
        return Ok(TreeRead::TagMissing);
    };
    let dir = tempfile::tempdir()
        .map_err(|e| host_failure(format!("a private temp dir could not be made: {e}")))?;
    let tree = dir.path().join("tree");
    match git.checkout_tree(repo, &commit).await? {
        Some(id) => {
            git.materialize(&GitDir::Checkout(repo.to_path_buf()), &id, &tree)
                .await?;
        }
        // Nothing at the path: the empty tree below is no project.
        None => std::fs::create_dir_all(&tree)
            .map_err(|e| host_failure(format!("the tree dir could not be made: {e}")))?,
    }
    let digest = build_artifact(&tree)?.digest;
    let providers = providers
        .iter()
        .map(|name| {
            if provider_absent(&tree, name) {
                Ok(NativeProvider {
                    name: name.clone(),
                    nodes: BTreeMap::new(),
                    groups: None,
                })
            } else {
                read_provider(&tree, name)
            }
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(TreeRead::Read(ReleaseTree {
        release: tag.to_string(),
        digest,
        providers,
    }))
}

/// Whether `tree` holds nothing of provider `name`: neither `tags/<name>` nor
/// the legacy `tags/<name>.json`. A legacy file is left to [`read_provider`],
/// which refuses it.
fn provider_absent(tree: &Path, name: &str) -> bool {
    let missing = |rel: String| {
        std::fs::symlink_metadata(tree.join(rel))
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    };
    missing(format!("{TAGS_DIR}/{name}"))
        && missing(format!("{TAGS_DIR}/{}.json", encode_fs_name(name)))
}

/// What the check concluded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DriftStatus {
    /// Every live file and tag compared equals one of the two releases.
    None,
    /// Some equal neither, and `--allow-release-drift` let the deploy go on.
    Found,
    /// The check was not made; `reason` says why.
    NotChecked,
}

/// `data.release_drift`: live files and tags that equal neither the previous
/// release nor the one being deployed. Paths only, never content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReleaseDriftReport {
    /// What the check concluded.
    pub status: DriftStatus,
    /// With `not_checked`, why: `no_release_record`, `git_managed`,
    /// `rehearsal`, `rollback_run` or `previous_release_unreadable`. With
    /// `none` or `found`, `git_managed` when only the owned tags were compared
    /// here, because the git gates compare the project files; otherwise null.
    pub reason: Option<String>,
    /// The release the gateway last received, as recorded; null without a
    /// record.
    pub previous_release: Option<String>,
    /// Project member keys equal to neither release, byte-sorted, capped.
    pub files: Vec<String>,
    /// Full count of those files.
    pub files_count: usize,
    /// Tags equal to neither release (`<provider>/<path>`), byte-sorted,
    /// capped.
    pub tags: Vec<String>,
    /// Full count of those tags.
    pub tags_count: usize,
    /// The `--allow-release-drift` reason, when it let a refusal pass.
    pub allowed: Option<String>,
    /// The previous release's tag was read and its project digest is not the
    /// `artifact_sha256` the record says was deployed: the tag is not exactly
    /// what the gateway received, which a warning names. False when they are
    /// equal or the tag was not read.
    pub previous_release_digest_mismatch: bool,
}

impl ReleaseDriftReport {
    /// The check was not made, for `reason`.
    pub fn not_checked(reason: &str, previous_release: Option<&str>) -> Self {
        Self {
            status: DriftStatus::NotChecked,
            reason: Some(reason.to_string()),
            ..Self::none(previous_release)
        }
    }

    /// Nothing found; `status` and the lists are the caller's to change.
    fn none(previous_release: Option<&str>) -> Self {
        Self {
            status: DriftStatus::None,
            reason: None,
            previous_release: previous_release.map(str::to_string),
            files: Vec::new(),
            files_count: 0,
            tags: Vec::new(),
            tags_count: 0,
            allowed: None,
            previous_release_digest_mismatch: false,
        }
    }
}

/// The drift check of one deploy over a release record: what is live and the
/// new release, both already read.
pub struct DriftCheck<'a> {
    /// The checkout that holds the previous release's tag.
    pub repo: &'a Path,
    /// The release the gateway last received.
    pub record: &'a ReleaseRecord,
    /// The live project's digest; `None` when the gateway lacks the project.
    pub live: Option<&'a CanonicalDigest>,
    /// The new release's digest.
    pub new: &'a CanonicalDigest,
    /// The live nodes of the owned providers, keyed as [`drifted_tags`] takes
    /// them.
    pub live_tags: &'a BTreeMap<String, BTreeMap<String, Value>>,
    /// The new release's owned providers.
    pub new_tags: &'a [NativeProvider],
    /// The deploy's plan of the owned providers; `None` when the project
    /// owns none.
    pub tag_plan: Option<&'a TagPlan>,
    /// The git gates compared the live project files: only the owned tags are
    /// compared here.
    pub files_by_git: bool,
    /// The `--allow-release-drift` reason.
    pub allow: Option<&'a str>,
}

impl DriftCheck<'_> {
    /// Compare, and refuse drift (gate `release_drift`) or a previous release
    /// that cannot be read (gate `release_drift_unverifiable`) unless the
    /// reason was given, which is then a warning. No git runs when the
    /// previous release cannot change the answer.
    pub async fn run(
        &self,
        git: &HostGit,
        warnings: &mut Vec<String>,
    ) -> Result<ReleaseDriftReport, CoreError> {
        let project = &self.record.project;
        let release = self.record.release.as_str();
        let none = ReleaseDriftReport {
            reason: self.files_by_git.then(|| "git_managed".to_string()),
            ..ReleaseDriftReport::none(Some(release))
        };
        let files_need = !self.files_by_git && self.files_need_previous();
        let open_tags = self.tags_needing_previous();
        if !files_need && open_tags.is_empty() {
            return Ok(none);
        }
        let providers: Vec<String> = self.new_tags.iter().map(|p| p.name.clone()).collect();
        let previous = match read_release_tree(git, self.repo, release, &providers).await {
            Ok(TreeRead::Read(tree)) => tree,
            // No such tag, or a tree that is no valid project: nothing to
            // compare with, which is never "no drift".
            Ok(TreeRead::TagMissing) | Err(CoreError::DeployTreeInvalid(_)) => {
                let Some(reason) = self.allow else {
                    return Err(CoreError::DestructiveChangeRefused {
                        gate: "release_drift_unverifiable".to_string(),
                        keys: vec![release.to_string()],
                        count: 1,
                    });
                };
                warnings.push(format!(
                    "project {project}: the previous release {release} cannot be read from \
                     --repo, so live files and tags that equal neither release were not \
                     looked for (--allow-release-drift: {reason})"
                ));
                return Ok(ReleaseDriftReport {
                    allowed: Some(reason.to_string()),
                    ..ReleaseDriftReport::not_checked("previous_release_unreadable", Some(release))
                });
            }
            Err(other) => return Err(other),
        };
        // The tag is only taken to be what the gateway received: say so when
        // its digest is not the one the record holds.
        let recorded = self.record.artifact_sha256.as_str();
        let none = ReleaseDriftReport {
            previous_release_digest_mismatch: previous.digest.sha256 != recorded,
            ..none
        };
        if none.previous_release_digest_mismatch {
            warnings.push(format!(
                "project {project}: the previous release {release} in --repo holds project digest \
                 {tag}, but the release record says {recorded} was deployed; live files and tags \
                 were compared with the tag",
                tag = previous.digest.sha256
            ));
        }
        let files = match self.live {
            Some(live) if files_need => drifted_files(live, &previous.digest, self.new),
            _ => Vec::new(),
        };
        let mut tags = drifted_tags(self.live_tags, &previous.providers, self.new_tags);
        // A node the plan neither changes nor removes is left alone by the
        // deploy.
        tags.retain(|tag| open_tags.contains(tag));
        if files.is_empty() && tags.is_empty() {
            return Ok(none);
        }
        let Some(reason) = self.allow else {
            let keys: Vec<String> = files
                .into_iter()
                .chain(tags.into_iter().map(|tag| format!("tag:{tag}")))
                .collect();
            return Err(CoreError::DestructiveChangeRefused {
                gate: "release_drift".to_string(),
                count: keys.len(),
                keys,
            });
        };
        warnings.push(format!(
            "project {project}: the deploy goes over {} file(s) and {} tag(s) that equal neither \
             {release} nor this release (--allow-release-drift: {reason})",
            files.len(),
            tags.len()
        ));
        let (files, files_count) = capped(files);
        let (tags, tags_count) = capped(tags);
        Ok(ReleaseDriftReport {
            status: DriftStatus::Found,
            files,
            files_count,
            tags,
            tags_count,
            allowed: Some(reason.to_string()),
            ..none
        })
    }

    /// Whether a live file could be drift: the live project is neither the new
    /// release nor what the record says was deployed, and some live file
    /// differs from the new release.
    fn files_need_previous(&self) -> bool {
        self.live.is_some_and(|live| {
            live.sha256 != self.new.sha256
                && live.sha256 != self.record.artifact_sha256
                && live
                    .members
                    .iter()
                    .any(|(key, hash)| self.new.members.get(key) != Some(hash))
        })
    }

    /// The live tags that could be drift, as `<provider>/<path>`: those the
    /// plan changes or removes. A node the plan leaves alone (equal to the new
    /// release, or held by a live node below it that stays) is never drift.
    fn tags_needing_previous(&self) -> BTreeSet<String> {
        let Some(plan) = self.tag_plan else {
            return BTreeSet::new();
        };
        plan.providers
            .iter()
            .flat_map(|p| {
                let changed = p.changed.iter().map(|c| c.path.as_str());
                changed
                    .chain(p.removed.iter().map(String::as_str))
                    .map(move |path| format!("{}/{path}", p.provider))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deploy::native_tags::NodeKind;
    use serde_json::json;

    fn digest(members: &[(&str, &str)]) -> CanonicalDigest {
        CanonicalDigest {
            sha256: String::new(),
            members: members
                .iter()
                .map(|(key, hash)| ((*key).to_string(), (*hash).to_string()))
                .collect(),
        }
    }

    fn provider(nodes: &[(&str, Value)]) -> NativeProvider {
        NativeProvider {
            name: "P".into(),
            nodes: nodes
                .iter()
                .map(|(path, json)| {
                    (
                        (*path).to_string(),
                        NativeNode {
                            path: (*path).to_string(),
                            kind: NodeKind::Tag,
                            json: json.clone(),
                            file: format!("tags/P/{path}.json"),
                        },
                    )
                })
                .collect(),
            groups: None,
        }
    }

    fn live(nodes: &[(&str, Value)]) -> BTreeMap<String, BTreeMap<String, Value>> {
        BTreeMap::from([(
            "P".to_string(),
            nodes
                .iter()
                .map(|(path, json)| ((*path).to_string(), json.clone()))
                .collect(),
        )])
    }

    fn atomic(item_path: &str) -> Value {
        json!({"tagType": "AtomicTag", "dataType": "Int4", "opcItemPath": item_path})
    }

    const T1: &str = "Folder/T1";

    #[test]
    fn file_equal_to_previous_is_not_drift() {
        let drift = drifted_files(
            &digest(&[("a", "h1")]),
            &digest(&[("a", "h1")]),
            &digest(&[("a", "h2")]),
        );
        assert_eq!(drift, Vec::<String>::new());
    }

    #[test]
    fn file_equal_to_new_is_not_drift() {
        let drift = drifted_files(
            &digest(&[("a", "h2")]),
            &digest(&[("a", "h1")]),
            &digest(&[("a", "h2")]),
        );
        assert_eq!(drift, Vec::<String>::new());
    }

    #[test]
    fn file_equal_to_neither_is_drift() {
        let drift = drifted_files(
            &digest(&[("a", "h3")]),
            &digest(&[("a", "h1")]),
            &digest(&[("a", "h2")]),
        );
        assert_eq!(drift, ["a"]);
    }

    #[test]
    fn gateway_only_file_is_drift() {
        let drift = drifted_files(
            &digest(&[("a", "h1"), ("b", "h9")]),
            &digest(&[("a", "h1")]),
            &digest(&[("a", "h1")]),
        );
        assert_eq!(drift, ["b"]);
    }

    #[test]
    fn file_missing_live_is_not_drift() {
        let drift = drifted_files(
            &digest(&[("a", "h1")]),
            &digest(&[("a", "h1"), ("c", "h4")]),
            &digest(&[("a", "h1"), ("c", "h4")]),
        );
        assert_eq!(drift, Vec::<String>::new());
    }

    #[test]
    fn tag_value_only_difference_is_not_drift() {
        let mut previous = atomic("ns=1;s=a");
        previous["value"] = json!(1);
        let mut new = atomic("ns=1;s=b");
        new["value"] = json!(1);
        let previous = [provider(&[(T1, previous)])];
        let new = [provider(&[(T1, new)])];
        // Same configuration as the previous release, another value.
        let mut like_previous = atomic("ns=1;s=a");
        like_previous["value"] = json!(7);
        assert_eq!(
            drifted_tags(&live(&[(T1, like_previous)]), &previous, &new),
            Vec::<String>::new()
        );
        // Same configuration as the new release, another value.
        let mut like_new = atomic("ns=1;s=b");
        like_new["value"] = json!(7);
        assert_eq!(
            drifted_tags(&live(&[(T1, like_new)]), &previous, &new),
            Vec::<String>::new()
        );
    }

    #[test]
    fn tag_config_equal_to_neither_is_drift() {
        let previous = [provider(&[(T1, atomic("ns=1;s=a"))])];
        let new = [provider(&[(T1, atomic("ns=1;s=b"))])];
        let drift = drifted_tags(&live(&[(T1, atomic("ns=1;s=c"))]), &previous, &new);
        assert_eq!(drift, ["P/Folder/T1"]);
    }

    #[test]
    fn live_tag_in_neither_release_is_not_drift() {
        let previous = [provider(&[(T1, atomic("ns=1;s=a"))])];
        let new = [provider(&[(T1, atomic("ns=1;s=b"))])];
        let drift = drifted_tags(&live(&[("Other/T9", atomic("ns=1;s=z"))]), &previous, &new);
        assert_eq!(drift, Vec::<String>::new());
    }

    /// Below `_types_/` a member's `value` is the type's default:
    /// configuration, so a change to it is drift where a runtime value is not.
    #[test]
    fn udt_default_value_change_below_types_is_drift() {
        const UDT: &str = "_types_/Motor";
        let udt = |default: i64| {
            json!({"tagType": "UdtType", "tags": [
                {"name": "Speed", "tagType": "AtomicTag", "dataType": "Int4", "value": default}
            ]})
        };
        let previous = [provider(&[(UDT, udt(1))])];
        let new = [provider(&[(UDT, udt(2))])];
        assert_eq!(
            drifted_tags(&live(&[(UDT, udt(1))]), &previous, &new),
            Vec::<String>::new()
        );
        assert_eq!(
            drifted_tags(&live(&[(UDT, udt(3))]), &previous, &new),
            ["P/_types_/Motor"]
        );
    }

    #[test]
    fn tag_removed_in_new_but_edited_live_is_drift() {
        let previous = [provider(&[(T1, atomic("ns=1;s=a"))])];
        let new = [provider(&[])];
        let drift = drifted_tags(&live(&[(T1, atomic("ns=1;s=c"))]), &previous, &new);
        assert_eq!(drift, ["P/Folder/T1"]);
    }
}
