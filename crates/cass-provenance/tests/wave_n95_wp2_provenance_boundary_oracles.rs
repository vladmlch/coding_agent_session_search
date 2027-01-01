//! Wave N.9.5 WP-2 (CASS): Provenance Origin & SourceFilter Oracles.
use cass_provenance::{Origin, SourceFilter, SourceKind};

#[test]
fn wp_2_cass_provenance_local_remote_and_whitespace_boundaries() {
    let local = Origin::local();
    assert_eq!(local.kind, SourceKind::Local);
    assert!(SourceFilter::Local.matches(&local));
    assert!(!SourceFilter::Remote.matches(&local));

    let remote = Origin::remote("  scaleway-node-1  ");
    assert_eq!(remote.kind, SourceKind::Ssh);
    assert!(SourceFilter::Remote.matches(&remote));
    assert!(SourceFilter::SourceId("scaleway-node-1".into()).matches(&remote));
    assert!(!SourceFilter::SourceId("scaleway-node-2".into()).matches(&remote));
}
