use serde::{Deserialize, Serialize};

/// Snapshot of AMD Strix Halo GPU & unified-RAM telemetry read from Linux sysfs/DRM.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelemetrySnapshot {
    pub gpu_busy_percent: Option<u8>,
    pub vram_used_bytes: Option<u64>,
    pub gtt_used_bytes: Option<u64>,
    pub edge_temp_millicelsius: Option<i64>,
}

/// Parse a trimmed unsigned integer from a Linux sysfs attribute file.
#[must_use]
pub fn parse_sysfs_u64(raw: &str) -> Option<u64> {
    raw.trim().parse::<u64>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sysfs_integer_with_trailing_newline() {
        assert_eq!(parse_sysfs_u64("4294967296\n"), Some(4_294_967_296));
        assert_eq!(parse_sysfs_u64("not-a-number"), None);
    }
}
