pub struct EnvGuard {
    key: &'static str,
    previous: Option<String>,
}

impl Drop for EnvGuard {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        if let Some(value) = &self.previous {
            // SAFETY: test helper restores prior process env for isolation.
            unsafe {
                std::env::set_var(self.key, value);
            }
        } else {
            // SAFETY: test helper restores prior process env for isolation.
            unsafe {
                std::env::remove_var(self.key);
            }
        }
    }
}

#[allow(unsafe_code)]
pub fn set_env_var(key: &'static str, value: impl AsRef<str>) -> EnvGuard {
    let previous = dotenvy::var(key).ok();
    // SAFETY: test helper toggles a process-local env var for isolation.
    unsafe {
        std::env::set_var(key, value.as_ref());
    }
    EnvGuard { key, previous }
}
