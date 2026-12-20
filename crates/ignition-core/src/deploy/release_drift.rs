//! Which live project files and tags match neither of two releases.
//!
//! A live file or tag that equals the previous release or the new one is fine:
//! the gateway holds the old release, or already holds the new one. One that
//! equals neither was changed on the gateway after the previous deploy, and a
//! deploy would overwrite that change. The rules:
//!
//! - **Files.** A gateway-only file is drift. A file a release holds and the
//!   gateway lacks is not.
//! - **Tags.** A live tag neither release holds belongs to someone else and is
//!   not drift. A tag a release holds is compared in configuration only
//!   ([`diff_properties`]), so a runtime value never counts.
//!
//! Every result names paths, never content. The comparisons are pure: digests
//! and nodes in, paths out. [`read_release_tree`] is the one function here that
//! reads git: it gets the previous release's digest and nodes out of the
//! operator's checkout.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::Value;

use super::git_remote::{GitDir, HostGit, host_failure};
use super::native_tags::{NativeNode, NativeProvider, TAGS_DIR, encode_fs_name, read_provider};
use super::project_artifact::{CanonicalDigest, build_artifact};
use super::tag_canon::{CanonOpts, diff_properties, in_types};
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
/// node in configuration. `false` when the release holds no such node.
pub fn node_matches(release: Option<&NativeNode>, live: &Value, path: &str) -> bool {
    let Some(node) = release else {
        return false;
    };
    let opts = CanonOpts {
        // Below `_types_/` a member's value is the type's default:
        // configuration, never stripped.
        strip_values: !in_types(path),
        created: false,
        exports: false,
    };
    diff_properties(&node.json, live, path, opts).is_empty()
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
/// The tree is materialised into a temp dir from git's objects, so the
/// checkout's HEAD, index and work tree are untouched. A provider the tag has
/// no `tags/<P>/` directory for is empty: the release may predate it. Any
/// other failure, a legacy single-file provider included, is returned.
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
    git.materialize(&GitDir::Checkout(repo.to_path_buf()), &commit, &tree)
        .await?;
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

    #[test]
    fn tag_removed_in_new_but_edited_live_is_drift() {
        let previous = [provider(&[(T1, atomic("ns=1;s=a"))])];
        let new = [provider(&[])];
        let drift = drifted_tags(&live(&[(T1, atomic("ns=1;s=c"))]), &previous, &new);
        assert_eq!(drift, ["P/Folder/T1"]);
    }
}
