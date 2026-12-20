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
//! Every result names paths, never content. Pure: digests and nodes in, paths
//! out.

use std::collections::BTreeMap;

use serde_json::Value;

use super::native_tags::{NativeNode, NativeProvider};
use super::project_artifact::CanonicalDigest;
use super::tag_canon::{CanonOpts, diff_properties, in_types};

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
