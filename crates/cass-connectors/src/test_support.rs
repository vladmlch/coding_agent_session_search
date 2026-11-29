use std::ffi::OsString;
use std::process::Command;

pub fn cass_env_keys(explicit: impl IntoIterator<Item = OsString>) -> Vec<OsString> {
    std::env::vars_os()
        .map(|(key, _)| key)
        .chain(explicit)
        .filter(|key| key.to_string_lossy().starts_with("CASS_"))
        .collect()
}

/// Call before applying the fixture's explicit CASS_* settings.
pub fn sanitize_cass_env(command: &mut Command) -> &mut Command {
    let keys = cass_env_keys(command.get_envs().map(|(key, _)| key.to_os_string()));
    for key in keys {
        command.env_remove(key);
    }
    command
}
