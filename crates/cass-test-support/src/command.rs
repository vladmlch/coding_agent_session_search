pub use cass_connectors::test_support::sanitize_cass_env;

pub fn sanitize_cass_command(command: &mut std::process::Command) {
    sanitize_cass_env(command);
}

pub fn sanitize_assert_cass_command(command: &mut assert_cmd::Command) {
    let keys = cass_connectors::test_support::cass_env_keys(
        command.get_envs().map(|(key, _)| key.to_os_string()),
    );
    for key in keys {
        command.env_remove(key);
    }
}
