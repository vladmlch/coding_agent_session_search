//! Wave N.9.3 Provenance Boundary Oracle Tests — cass-provenance
//! Reinforces killed holdout invariants (N92-BH-CASS-002, 009, 015) around
//! local vs remote classification, source_id trimming, and empty-filter rejection.

use cass_provenance::{SourceFilter, SourceKind, Origin};

#[test]
fn n93_provenance_local_vs_remote_kind_and_filter_exactness() {
    let local = Origin::local();
    assert_eq!(local.kind, SourceKind::Local);
    assert!(local.is_local());
    assert!(SourceFilter::Local.matches(&local));
    assert!(!SourceFilter::Remote.matches(&local));

    let remote = Origin::remote("work-laptop");
    assert_eq!(remote.kind, SourceKind::Ssh);
    assert!(!remote.is_local());
    assert!(!SourceFilter::Local.matches(&remote));
    assert!(SourceFilter::Remote.matches(&remote));

    let padded = Origin::remote("  work-laptop  ");
    assert!(
        SourceFilter::SourceId("work-laptop".to_string()).matches(&padded),
        "trimmed source_id must match exact filter id"
    );
    assert!(
        !SourceFilter::SourceId("other-host".to_string()).matches(&padded),
        "distinct source_id must not match"
    );
    assert!(
        !SourceFilter::SourceId(String::new()).matches(&padded),
        "empty source_id filter must fail closed"
    );
}
