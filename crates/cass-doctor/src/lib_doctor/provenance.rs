#[allow(unused_imports)]
use crate::lib_doctor::*;
#[allow(unused_imports)]
use anyhow::Result;
#[allow(unused_imports)]
use cass_indexer::indexer::IndexOptions;
#[allow(unused_imports)]
use cass_model::model::cli_error_kind::ErrorKind as CliErrorKind;
#[allow(unused_imports)]
use cass_model::robot_budget_envelope::BudgetSnapshot;
#[allow(unused_imports)]
use cass_storage::franken_sync::compat::{
    ConnectionExt, OpenFlags as FrankenOpenFlags, RowExt,
    open_with_flags as open_franken_with_flags,
};
#[allow(unused_imports)]
use chrono::Utc;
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

#[doc(hidden)]
pub fn canonical_followup_source_id(source_id: Option<&str>) -> Option<String> {
    let trimmed = source_id?.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.eq_ignore_ascii_case(cass_connectors::sources::provenance::LOCAL_SOURCE_ID) {
        Some(cass_connectors::sources::provenance::LOCAL_SOURCE_ID.to_string())
    } else {
        Some(trimmed.to_string())
    }
}

#[doc(hidden)]
pub fn followup_source_is_local(source_id: Option<&str>) -> bool {
    canonical_followup_source_id(source_id).as_deref()
        == Some(cass_connectors::sources::provenance::LOCAL_SOURCE_ID)
}

#[doc(hidden)]
pub fn normalized_provenance_origin_host(origin_host: Option<&str>) -> Option<String> {
    origin_host
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

#[doc(hidden)]
pub fn normalized_provenance_source_id(
    source_id: &str,
    origin_kind: Option<&str>,
    origin_host: Option<&str>,
) -> String {
    if let Some(source_id) = canonical_followup_source_id(Some(source_id)) {
        return source_id;
    }

    if let Some(host) = normalized_provenance_origin_host(origin_host) {
        return host;
    }

    if let Some(kind) = origin_kind.map(str::trim).filter(|value| !value.is_empty())
        && (kind.eq_ignore_ascii_case("ssh") || kind.eq_ignore_ascii_case("remote"))
    {
        return "remote".to_string();
    }

    cass_connectors::sources::provenance::LOCAL_SOURCE_ID.to_string()
}

#[doc(hidden)]
pub fn normalized_provenance_origin_kind(
    normalized_source_id: &str,
    origin_kind: Option<&str>,
) -> String {
    if let Some(kind) = origin_kind.map(str::trim).filter(|value| !value.is_empty()) {
        if kind.eq_ignore_ascii_case("local") {
            return cass_connectors::sources::provenance::LOCAL_SOURCE_ID.to_string();
        }
        if kind.eq_ignore_ascii_case("ssh") || kind.eq_ignore_ascii_case("remote") {
            return "remote".to_string();
        }
        return kind.to_ascii_lowercase();
    }

    if followup_source_is_local(Some(normalized_source_id)) {
        cass_connectors::sources::provenance::LOCAL_SOURCE_ID.to_string()
    } else {
        "remote".to_string()
    }
}
