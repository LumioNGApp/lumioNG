//! The marker 0.6.0 left in prefs files after moving old settings into them.

/// Marks a prefs file as already migrated; kept across "reset to default".
pub const MIGRATED_KEY: &str = "__migrated_v1";
