use tracing_subscriber::{EnvFilter, fmt};

/// Initialise tracing once. Safe to call from tests/binaries.
pub fn init() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = fmt().with_env_filter(filter).try_init();
}
