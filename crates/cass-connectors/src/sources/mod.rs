//! Source configuration and provenance for cass.
//!
//! This module defines the local source model. In the local-only build,
//! `type = "local"` entries name extra directories indexed in place, and
//! historical `type = "ssh"` entries survive as inert archive records whose
//! previously mirrored conversations stay searchable and filterable. Remote
//! synchronization (SSH/SFTP/rsync/Tailscale) was removed; nothing in this
//! module opens a connection.
//!
//! # Architecture
//!
//! - **config**: Configuration types for sources (`sources.toml`)
//! - **provenance**: Types for tracking conversation origins, including the
//!   byte-stable archive directory naming old mirrors depend on
//!
//! # Configuration
//!
//! Sources are configured in `~/.config/cass/sources.toml`:
//!
//! ```toml
//! [[sources]]
//! name = "archive-box"
//! type = "local"
//! paths = ["/Volumes/old-sessions"]
//! ```
//!
//! # Provenance
//!
//! Each conversation tracks where it came from via [`provenance::Origin`]:
//!
//! ```rust,ignore
//! use cass_connectors::sources::provenance::{Origin, SourceKind};
//!
//! // Local conversation
//! let local = Origin::local();
//!
//! // Archived remote conversation
//! let remote = Origin::remote("work-laptop");
//! ```

pub mod config;
pub mod config_validation;
pub mod provenance;

pub use cass_runtime_support::child_process::{
    configure_child_process_group, wait_for_child_output_with_limit,
};

// Re-export commonly used config types
pub use config::{
    ConfigError, PathMapping, Platform, SourceDefinition, SourcesConfig, SyncSchedule,
};

// Re-export commonly used provenance types
pub use provenance::{LOCAL_SOURCE_ID, Origin, Source, SourceFilter, SourceKind};
