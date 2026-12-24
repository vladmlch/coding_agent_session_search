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

#[cfg(test)]
mod tests {
    use super::{cass_env_keys, sanitize_cass_env};
    use std::collections::HashMap;
    use std::ffi::{OsStr, OsString};
    use std::process::Command;

    #[test]
    fn cass_env_keys_filters_explicit_and_includes_ambient_cass_vars() {
        let explicit = vec![
            OsString::from("CASS_TEST_ALPHA"),
            OsString::from("PATH"),
            OsString::from("cass_lowercase_ignored"),
            OsString::from("NOT_CASS_PREFIX"),
            OsString::from("CASS_TEST_BETA"),
        ];

        let keys = cass_env_keys(explicit);

        assert!(keys.contains(&OsString::from("CASS_TEST_ALPHA")));
        assert!(keys.contains(&OsString::from("CASS_TEST_BETA")));
        assert!(!keys.contains(&OsString::from("PATH")));
        assert!(!keys.contains(&OsString::from("cass_lowercase_ignored")));
        assert!(!keys.contains(&OsString::from("NOT_CASS_PREFIX")));
        assert!(keys.iter().all(|k| k.to_string_lossy().starts_with("CASS_")));

        for (ambient_key, _) in std::env::vars_os() {
            if ambient_key.to_string_lossy().starts_with("CASS_") {
                assert!(keys.contains(&ambient_key));
            } else {
                assert!(!keys.contains(&ambient_key));
            }
        }
    }

    #[test]
    fn sanitize_cass_env_removes_cass_vars_and_preserves_others() {
        let mut cmd = Command::new("env");
        cmd.env("CASS_TEST_REMOVE_ME", "secret")
            .env("CASS_TEST_ALSO_REMOVE", "123")
            .env("NON_CASS_KEEP_ME", "value");

        sanitize_cass_env(&mut cmd).env("CASS_TEST_SET_AFTER", "fixture");

        let envs: HashMap<&OsStr, Option<&OsStr>> = cmd.get_envs().collect();

        assert_eq!(envs.get(OsStr::new("CASS_TEST_REMOVE_ME")), Some(&None));
        assert_eq!(envs.get(OsStr::new("CASS_TEST_ALSO_REMOVE")), Some(&None));
        assert_eq!(
            envs.get(OsStr::new("NON_CASS_KEEP_ME")),
            Some(&Some(OsStr::new("value")))
        );
        assert_eq!(
            envs.get(OsStr::new("CASS_TEST_SET_AFTER")),
            Some(&Some(OsStr::new("fixture")))
        );

        for (ambient_key, _) in std::env::vars_os() {
            if ambient_key.to_string_lossy().starts_with("CASS_") {
                assert_eq!(envs.get(ambient_key.as_os_str()), Some(&None));
            }
        }
    }
}
