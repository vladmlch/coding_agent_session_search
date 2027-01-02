//! Linux mount boundaries are distinct from filesystem-device boundaries.
//! A bind mount can expose unrelated files with the same st_dev and nlink=1.
//! Check the current thread's mount namespace before walking a bundle and on
//! both sides of the retention rename. This is not an atomic mount-operation
//! exclusion: operators must not change mounts during inspection/reclamation.

use super::Budget;
use std::io;
use std::path::Path;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct MountBoundary {
    pub(super) enclosing_is_overlay: bool,
}

pub(super) fn check(path: &Path, budget: &mut Budget) -> io::Result<()> {
    check_boundary(path, budget).map(|_| ())
}

pub(super) fn check_boundary(path: &Path, budget: &mut Budget) -> io::Result<MountBoundary> {
    budget.check()?;
    #[cfg(target_os = "linux")]
    let boundary = {
        // Do not substitute /proc/mounts or the leader's namespace: mountinfo
        // names bind mounts too, and a thread can have a different namespace.
        let canonical = std::fs::canonicalize(path)?;
        let input = std::fs::File::open("/proc/thread-self/mountinfo").map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("cannot verify quarantine mount boundary: {error}"),
            )
        })?;
        check_boundary_reader(input, &canonical, budget)?
    };
    #[cfg(not(target_os = "linux"))]
    let boundary = {
        let _ = path;
        MountBoundary::default()
    };
    budget.check()?;
    Ok(boundary)
}

#[cfg(target_os = "linux")]
const MAX_SNAPSHOT_BYTES: usize = 1024 * 1024;
#[cfg(target_os = "linux")]
const MAX_WORK_BYTES: usize = 16 * 1024 * 1024;

#[cfg(target_os = "linux")]
fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(target_os = "linux")]
struct MountEntry {
    mountpoint: std::path::PathBuf,
    fstype: Vec<u8>,
}

/// Bounded, byte-preserving parsing; no mount-point or payload file is opened.
/// Shared with fault-injected tests, never configurable through CLI/environment.
#[cfg(target_os = "linux")]
pub(super) fn check_reader(
    input: impl io::Read,
    canonical: &Path,
    budget: &mut Budget,
) -> io::Result<()> {
    check_boundary_reader(input, canonical, budget).map(|_| ())
}

/// Bounded, byte-preserving parsing returning enclosing mount boundary metadata.
/// Shared with fault-injected tests, never configurable through CLI/environment.
#[cfg(target_os = "linux")]
pub(super) fn check_boundary_reader(
    input: impl io::Read,
    canonical: &Path,
    budget: &mut Budget,
) -> io::Result<MountBoundary> {
    use std::io::Read;

    budget.check()?;
    let remaining = MAX_WORK_BYTES.saturating_sub(budget.mount_bytes);
    if remaining == 0 {
        return Err(invalid("quarantine mount-table work budget exhausted"));
    }
    let limit = remaining.min(MAX_SNAPSHOT_BYTES);
    let mut bytes = Vec::new();
    let result = input.take((limit + 1) as u64).read_to_end(&mut bytes);
    // Charge even partial/error reads. One sentinel byte detects truncation;
    // a failed read cannot grant a fresh allowance to the next bundle.
    budget.mount_bytes = budget.mount_bytes.saturating_add(bytes.len());
    result?;
    budget.check()?;
    if bytes.len() > limit {
        return Err(invalid("quarantine mount-table byte limit exceeded"));
    }
    if bytes.is_empty() || !bytes.ends_with(b"\n") {
        return Err(invalid("quarantine mount table is empty or truncated"));
    }
    if !canonical.is_absolute() {
        return Err(invalid("quarantine mount check requires an absolute path"));
    }
    let mut enclosing_len: Option<usize> = None;
    let mut enclosing_is_overlay = false;
    for line in bytes[..bytes.len() - 1].split(|&byte| byte == b'\n') {
        budget.check()?;
        let entry = parse_mount_entry(line)?;
        if entry.mountpoint.starts_with(canonical) {
            return Err(io::Error::other(format!(
                "quarantine contains mount point {:?}; retain for inspection",
                entry.mountpoint
            )));
        }
        // Track the most specific enclosing mount covering `canonical`. Use
        // `>=` so a later stacked mount at the exact same mountpoint shadows
        // the earlier base mount (standard Linux mountinfo ordering).
        if canonical.starts_with(&entry.mountpoint) {
            let len = entry.mountpoint.as_os_str().as_encoded_bytes().len();
            if enclosing_len.is_none_or(|best| len >= best) {
                enclosing_len = Some(len);
                enclosing_is_overlay = entry.fstype == b"overlay";
            }
        }
    }
    budget.check()?;
    if enclosing_len.is_none() {
        return Err(invalid(
            "quarantine path has no enclosing mount in mount table",
        ));
    }
    Ok(MountBoundary {
        enclosing_is_overlay,
    })
}

#[cfg(target_os = "linux")]
fn parse_mount_entry(line: &[u8]) -> io::Result<MountEntry> {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    use std::path::Component;

    let bad = || invalid("malformed quarantine mount table; retention refused");
    let decimal =
        |value: &[u8]| !value.is_empty() && value.iter().all(|byte| byte.is_ascii_digit());
    let mut fields = line
        .split(|&byte| byte == b' ')
        .filter(|field| !field.is_empty());
    if !decimal(fields.next().ok_or_else(bad)?) || !decimal(fields.next().ok_or_else(bad)?) {
        return Err(bad());
    }
    let mut device = fields.next().ok_or_else(bad)?.split(|&byte| byte == b':');
    if !decimal(device.next().ok_or_else(bad)?)
        || !decimal(device.next().ok_or_else(bad)?)
        || device.next().is_some()
    {
        return Err(bad());
    }
    // The root is a path within the filesystem, except for kernel-object
    // mounts: nsfs reports e.g. `net:[4026531833]` (Docker and `ip netns`
    // namespace mounts), and rejecting that line refused retention on every
    // such host. Accept exactly that shape; other non-path roots stay malformed.
    let root = fields.next().ok_or_else(bad)?;
    if !root.starts_with(b"/") && !is_kernel_object_root(root) {
        return Err(bad());
    }
    let encoded = fields.next().ok_or_else(bad)?;
    fields.next().ok_or_else(bad)?; // Per-mount options.
    // The kernel contract requires ignoring unrecognized optional fields.
    if !fields.by_ref().any(|field| field == b"-") {
        return Err(bad());
    }
    // First token after '-' is fstype, followed by source and superblock options.
    let fstype = fields.next().ok_or_else(bad)?.to_vec();
    fields.next().ok_or_else(bad)?; // Mount source.
    fields.next().ok_or_else(bad)?; // Superblock options.
    if fields.next().is_some() || line.contains(&0) {
        return Err(bad());
    }
    let mut decoded = Vec::with_capacity(encoded.len());
    let mut offset = 0;
    while offset < encoded.len() {
        if encoded[offset] == b'\\' {
            let escape = encoded.get(offset..offset + 4).ok_or_else(bad)?;
            decoded.push(match escape {
                b"\\040" => b' ',
                b"\\011" => b'\t',
                b"\\012" => b'\n',
                b"\\134" => b'\\',
                _ => return Err(bad()),
            });
            offset += 4;
        } else {
            decoded.push(encoded[offset]);
            offset += 1;
        }
    }
    let mountpoint = std::path::PathBuf::from(OsString::from_vec(decoded));
    if !mountpoint.is_absolute()
        || mountpoint
            .components()
            .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(bad());
    }
    Ok(MountEntry { mountpoint, fstype })
}

/// `<name>:[<digits>]`, the root a kernel-object mount (nsfs) reports in
/// mountinfo, e.g. `net:[4026531833]`.
#[cfg(target_os = "linux")]
fn is_kernel_object_root(root: &[u8]) -> bool {
    let Some(colon) = root.iter().position(|&byte| byte == b':') else {
        return false;
    };
    let (name, rest) = root.split_at(colon);
    !name.is_empty()
        && name
            .iter()
            .all(|&byte| byte.is_ascii_lowercase() || byte == b'_')
        && rest.len() >= 4
        && rest.starts_with(b":[")
        && rest.ends_with(b"]")
        && rest[2..rest.len() - 1].iter().all(u8::is_ascii_digit)
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
