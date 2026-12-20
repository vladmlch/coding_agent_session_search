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
use crate::{lib_doctor::*, *};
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

pub(crate) fn robot_format_from_env() -> Option<RobotFormat> {
    dotenvy::var("CASS_OUTPUT_FORMAT")
        .ok()
        .and_then(|val| match val.trim().to_ascii_lowercase().as_str() {
            "json" => Some(RobotFormat::Json),
            "jsonl" => Some(RobotFormat::Jsonl),
            "compact" => Some(RobotFormat::Compact),
            "sessions" => Some(RobotFormat::Sessions),
            "toon" => Some(RobotFormat::Toon),
            _ => None,
        })
        .or_else(|| {
            dotenvy::var("TOON_DEFAULT_FORMAT").ok().and_then(|val| {
                match val.trim().to_ascii_lowercase().as_str() {
                    "toon" => Some(RobotFormat::Toon),
                    "json" => Some(RobotFormat::Json),
                    _ => None,
                }
            })
        })
}

pub(crate) fn apply_wrap(line: &str, wrap: WrapConfig) -> String {
    let width = wrap.effective_width();
    if line.trim().is_empty() || width.is_none() {
        return line.trim_end().to_string();
    }
    let width = width.unwrap_or(usize::MAX);
    if line.len() <= width {
        return line.trim_end().to_string();
    }

    let mut out = String::new();
    let mut current = String::new();
    for word in line.split_whitespace() {
        if current.len() + word.len() + 1 > width && !current.is_empty() {
            out.push_str(current.trim_end());
            out.push('\n');
            current.clear();
        }
        current.push_str(word);
        current.push(' ');
    }
    if !current.is_empty() {
        out.push_str(current.trim_end());
    }
    out
}

pub(crate) fn toon_encode_options_from_env() -> toon::EncodeOptions {
    let indent = match dotenvy::var("TOON_INDENT") {
        Ok(v) if !v.trim().is_empty() => match v.parse::<usize>() {
            Ok(n) => Some(n),
            Err(e) => {
                warn!("invalid TOON_INDENT={v}: {e} (ignoring)");
                None
            }
        },
        _ => None,
    };

    let key_folding = match dotenvy::var("TOON_KEY_FOLDING") {
        Ok(v) => match v.trim().to_ascii_lowercase().as_str() {
            "" | "off" | "0" | "false" => Some(toon::options::KeyFoldingMode::Off),
            "safe" => Some(toon::options::KeyFoldingMode::Safe),
            other => {
                warn!("invalid TOON_KEY_FOLDING={other} (expected off|safe); ignoring");
                None
            }
        },
        Err(_) => None,
    };

    toon::EncodeOptions {
        indent,
        delimiter: None,
        key_folding,
        flatten_depth: None,
        replacer: None,
    }
}

pub(crate) fn encode_structured_value(
    payload: serde_json::Value,
    format: RobotFormat,
) -> CliResult<String> {
    match format {
        RobotFormat::Json => serde_json::to_string_pretty(&payload),
        RobotFormat::Jsonl | RobotFormat::Compact | RobotFormat::Sessions => {
            serde_json::to_string(&payload)
        }
        RobotFormat::Toon => {
            return Ok(toon::encode(payload, Some(toon_encode_options_from_env())));
        }
    }
    .map_err(|error| CliError {
        code: 9,
        kind: CliErrorKind::EncodeJson.kind_str(),
        message: format!("failed to encode structured output: {error}"),
        hint: None,
        retryable: false,
    })
}

pub(crate) fn output_structured_value(
    payload: serde_json::Value,
    format: RobotFormat,
) -> CliResult<()> {
    let output_error = |action: &str, error: &dyn std::fmt::Display| CliError {
        code: 9,
        kind: CliErrorKind::EncodeJson.kind_str(),
        message: format!("failed to {action} structured output: {error}"),
        hint: None,
        retryable: false,
    };
    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::new(stdout.lock());

    match format {
        RobotFormat::Json => {
            serde_json::to_writer_pretty(&mut out, &payload)
                .map_err(|error| output_error("encode JSON", &error))?;
            writeln!(&mut out).map_err(|error| output_error("write JSON newline", &error))?;
        }
        RobotFormat::Jsonl | RobotFormat::Compact | RobotFormat::Sessions => {
            serde_json::to_writer(&mut out, &payload)
                .map_err(|error| output_error("encode compact JSON", &error))?;
            writeln!(&mut out)
                .map_err(|error| output_error("write compact JSON newline", &error))?;
        }
        RobotFormat::Toon => {
            let toon_str = toon::encode(payload, Some(toon_encode_options_from_env()));
            out.write_all(toon_str.as_bytes())
                .map_err(|error| output_error("write TOON", &error))?;
        }
    }

    out.flush().map_err(|error| output_error("flush", &error))?;
    Ok(())
}
