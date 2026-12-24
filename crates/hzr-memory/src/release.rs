use std::path::PathBuf;

pub const ICM_VERSION: &str = "0.11.9";
pub const ICM_TAG: &str = "icm-v0.11.9";
pub const ICM_COMMIT: &str = "34626a69996e8dc983a7c64d96400dc06807f045";
pub const ICM_MCP_SERVER_VERSION: &str = "0.11.9";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IcmInstallation {
    pub executable: PathBuf,
    pub version: String,
    pub sha256: Option<String>,
}
