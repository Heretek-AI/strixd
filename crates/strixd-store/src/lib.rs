use thiserror::Error;

/// SQLite persistence layer for runtime state, downloads, chat history,
/// prompt library, and benchmark runs. Implemented in Milestone M2.
#[derive(Debug, Error)]
pub enum StoreError {
    #[error("store not initialized")]
    Uninitialized,
}

#[must_use]
pub const fn schema_version() -> u32 {
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_schema_version_is_one() {
        assert_eq!(schema_version(), 1);
    }
}
