#[allow(unused_imports)]
use crate::franken_sync::compat::{
    ConnectionExt, OpenFlags as FrankenOpenFlags, RowExt,
    open_with_flags as open_franken_with_flags,
};
#[allow(unused_imports)]
use crate::indexer::IndexOptions;
#[allow(unused_imports)]
use crate::model::cli_error_kind::ErrorKind as CliErrorKind;
#[allow(unused_imports)]
use crate::robot_budget_envelope::BudgetSnapshot;
#[allow(unused_imports)]
use crate::{cli_app::*, cli_root::*, lib_doctor::*, *};
#[allow(unused_imports)]
use anyhow::Result;
#[allow(unused_imports)]
use base64::prelude::*;
#[allow(unused_imports)]
use chrono::Utc;
#[allow(unused_imports)]
use clap::{Arg, ArgAction, Command, CommandFactory, Parser, Subcommand, ValueEnum, ValueHint};
#[allow(unused_imports)]
use serde::{Deserialize, Serialize};
#[allow(unused_imports)]
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
#[allow(unused_imports)]
use std::fs::{File, OpenOptions};
#[allow(unused_imports)]
use std::io::{self, BufRead, BufReader, IsTerminal, Read, Seek, SeekFrom, Write};
#[allow(unused_imports)]
use std::path::{Path, PathBuf};
#[allow(unused_imports)]
use std::sync::{Arc, Mutex};
#[allow(unused_imports)]
use std::time::{Duration, Instant};
#[allow(unused_imports)]
use tracing::{info, warn};
#[allow(unused_imports)]
use tracing_subscriber::{EnvFilter, layer::SubscriberExt, util::SubscriberInitExt};

#[allow(unused_imports)]
pub(crate) use crate::lib_doctor::{
    ReadinessCommandRecommendation, build_truth_table_for_data_dir, build_truth_table_from_state,
    cass_dataset_command, print_human_readiness_section, readiness_command_recommendation,
    readiness_recommended_commands, semantic_recommended_action, shell_quote_arg,
};

#[cfg(test)]
use cass_doctor::test_support::{lexical_readiness_from_state, semantic_readiness_from_state};

#[cfg(test)]
mod readiness_projection_tests {
    use super::semantic_readiness_from_state;
    use crate::search::readiness::SemanticReadinessState;
    use serde_json::json;

    #[test]
    fn semantic_readiness_requires_current_db_match_for_fast_tier() {
        let state = json!({
            "semantic": {
                "availability": "index_building",
                "can_search": false,
                "fast_tier": {
                    "ready": true,
                    "current_db_matches": false
                },
                "quality_tier": {
                    "ready": false,
                    "current_db_matches": null
                },
                "checkpoint": {
                    "active": true
                },
                "backlog": {
                    "pending_work": true
                }
            }
        });

        assert_eq!(
            semantic_readiness_from_state(&state),
            SemanticReadinessState::Backfilling
        );
    }

    #[test]
    fn semantic_readiness_accepts_current_fast_tier() {
        let state = json!({
            "semantic": {
                "availability": "index_building",
                "can_search": true,
                "fast_tier": {
                    "ready": true,
                    "current_db_matches": true
                },
                "quality_tier": {
                    "ready": false,
                    "current_db_matches": null
                },
                "checkpoint": {
                    "active": false
                },
                "backlog": {
                    "pending_work": false
                }
            }
        });

        assert_eq!(
            semantic_readiness_from_state(&state),
            SemanticReadinessState::FastTierReady
        );
    }

    /// GH #368 defect 2: a non-quarantine asset-inspection error (the
    /// lexical-fingerprint open failing on a corrupt FTS5 structure) must NOT
    /// be classified searchable via the `fresh=false` fall-through.
    #[test]
    fn errored_lexical_index_is_corrupt_not_searchable() {
        use super::lexical_readiness_from_state;
        use crate::search::readiness::LexicalReadinessState;
        let state = json!({
            "index": {
                "exists": true,
                "status": "error",
                "fresh": false,
                "reason": "asset inspection failed: computing lexical storage fingerprint for /x: fts5: corrupt %_data record: structure segment count exceeds FTS5 maximum"
            },
            "rebuild": { "active": false }
        });
        let lexical = lexical_readiness_from_state(&state, false);
        assert_eq!(lexical, LexicalReadinessState::CorruptQuarantined);
        assert!(
            !lexical.is_searchable(),
            "an errored (corrupt-FTS) index must not report search usable (GH #368 defect 2)"
        );
    }

    /// A genuine `quarantin`ed error keeps mapping to CorruptQuarantined
    /// (unchanged by the defect-2 fix).
    #[test]
    fn quarantined_lexical_error_stays_corrupt_quarantined() {
        use super::lexical_readiness_from_state;
        use crate::search::readiness::LexicalReadinessState;
        let state = json!({
            "index": { "exists": true, "status": "error", "fresh": false,
                       "reason": "lexical index quarantined: schema_drift" },
            "rebuild": { "active": false }
        });
        assert_eq!(
            lexical_readiness_from_state(&state, false),
            LexicalReadinessState::CorruptQuarantined
        );
    }

    /// GH #369 non-regression: a merely-stale index (e.g. an *absent* FTS5
    /// shadow where the fingerprint open still succeeds and Tantivy serves
    /// search) has status != "error", so it stays StaleButSearchable — the
    /// defect-2 fix must not downgrade legitimately-searchable stale indexes.
    #[test]
    fn stale_healthy_index_stays_searchable() {
        use super::lexical_readiness_from_state;
        use crate::search::readiness::LexicalReadinessState;
        let state = json!({
            "index": { "exists": true, "status": "stale", "fresh": false },
            "rebuild": { "active": false }
        });
        let lexical = lexical_readiness_from_state(&state, false);
        assert_eq!(lexical, LexicalReadinessState::StaleButSearchable);
        assert!(
            lexical.is_searchable(),
            "a stale-but-healthy index must remain searchable (GH #369 absent-shadow case)"
        );

        let ready = json!({
            "index": { "exists": true, "status": "ready", "fresh": true },
            "rebuild": { "active": false }
        });
        assert_eq!(
            lexical_readiness_from_state(&ready, false),
            LexicalReadinessState::Ready
        );
    }
}
