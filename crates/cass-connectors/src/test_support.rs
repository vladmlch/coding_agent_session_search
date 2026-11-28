use std::ffi::OsString;
use std::process::Command;

/// Call before applying the fixture's explicit CASS_* settings.
pub fn sanitize_cass_env(command: &mut Command) -> &mut Command {
    let keys: Vec<OsString> = std::env::vars_os()
        .map(|(key, _)| key)
        .chain(command.get_envs().map(|(key, _)| key.to_os_string()))
        .filter(|key| key.to_string_lossy().starts_with("CASS_"))
        .collect();
    for key in keys {
        command.env_remove(key);
    }
    command
}
