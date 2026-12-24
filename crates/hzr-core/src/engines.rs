use serde::{Deserialize, Serialize};

const LOCKED_ENGINES: &str = include_str!("../../../engines.lock.toml");

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct EngineManifest {
    pub schema_version: u16,
    pub engine: Vec<EnginePin>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct EnginePin {
    pub name: String,
    pub version: String,
    pub tag: String,
    pub commit: String,
    pub repository: String,
    pub license: String,
    pub binary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub patches: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub patch_sha256: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifact_sha256: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integrity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_schema: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_manifest_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_diff_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_status_sha256: Option<String>,
}

pub fn locked_engines() -> Result<EngineManifest, toml::de::Error> {
    toml::from_str(LOCKED_ENGINES)
}

#[cfg(test)]
mod tests {
    use super::locked_engines;

    #[test]
    fn test_engine_lock_contains_current_grepai() {
        let manifest = locked_engines().expect("engine lock parses");
        let grepai = manifest
            .engine
            .iter()
            .find(|engine| engine.name == "grepai")
            .expect("grepai pin");

        assert_eq!(grepai.version, "1.2.0"); // 1.1.0: grepai upgrade
        assert_eq!(grepai.tag, "v1.2.0"); // 1.1.0
        assert_eq!(
            grepai.patches,
            // 1.1.0: upstream 0.38.0 ships the event-queue backpressure fix (#326)
            ["patches/grepai/1.2.0-disable-worktree-discovery.patch"]
        );
        assert_eq!(
            grepai.patch_sha256,
            [
                "8bae4bbd060cfa44d8b1cbcfe917800e822f5f36d2d4ff4e8b5dd63c44b692d1", // 1.1.0
            ]
        );

        let icm = manifest
            .engine
            .iter()
            .find(|engine| engine.name == "icm")
            .expect("ICM pin");
        // 0.13.0: ICM 0.11.9 включает recall v2 с нативным headroom и актуальный Cargo.lock,
        // поэтому остаётся единственный патч watchdog родительского PID.
        assert_eq!(icm.version, "0.11.9");
        assert_eq!(icm.tag, "icm-v0.11.9");
        assert_eq!(icm.patches, ["patches/icm/0.11.9-exit-with-parent.patch"]);
        assert_eq!(
            icm.patch_sha256,
            ["a1a2ac0df43658dad572fdad3110e564bfb5bc2a25e25af1e8d5a37b60330323"]
        );

        let caveman_code = manifest
            .engine
            .iter()
            .find(|engine| engine.name == "caveman-code")
            .expect("caveman-code pin");
        assert_eq!(caveman_code.version, "0.65.2");
        assert_eq!(
            caveman_code.commit,
            "4700b8fad23e45cedbb1a850f03ee9e2d4d49116"
        );
        assert!(caveman_code.integrity.is_some());
        assert_eq!(
            caveman_code.patches,
            ["integrations/caveman-code/vendor/SHA256SUMS"]
        );
        assert_eq!(
            caveman_code.patch_sha256,
            ["dc8d9f6d6b26bee37d6e0ccf563789e4325cfffae3f9910feef8333c52968e46"]
        );

        let node = manifest
            .engine
            .iter()
            .find(|engine| engine.name == "nodejs")
            .expect("Node.js runtime pin");
        assert_eq!(node.version, "22.17.1");
        assert_eq!(node.binary, "node");
        assert_eq!(node.runtime, Some(true));
        assert_eq!(node.artifacts.len(), 3);
        assert_eq!(node.artifacts.len(), node.artifact_sha256.len());

        let fork = manifest
            .engine
            .iter()
            .find(|engine| engine.name == "rtk")
            .expect("fork-core pin");
        assert_eq!(fork.runtime, Some(true));
        assert_eq!(
            fork.source_kind.as_deref(),
            Some("immutable-worktree-snapshot")
        );
        assert_eq!(fork.snapshot_schema, Some(2));
        assert_eq!(
            fork.snapshot_sha256.as_deref(),
            Some("f4296ec404f461d6fc03c966c0dc79caee6c3118a73d1ed1a078ded5529f0a16")
        );

        let agtx = manifest
            .engine
            .iter()
            .find(|engine| engine.name == "agtx")
            .expect("agtx pin");
        let observer = manifest
            .engine
            .iter()
            .find(|engine| engine.name == "hzr-agtx-observer")
            .expect("observer pin");
        for engine in [agtx, observer] {
            assert_eq!(engine.version, "1.0.4");
            assert_eq!(engine.commit, "d307c4c182dff19a65370a50403185cb826f7f49");
            assert_eq!(engine.repository, "https://github.com/fynnfluegge/agtx");
            assert_eq!(engine.runtime, Some(true));
            assert_eq!(engine.source_kind.as_deref(), Some("adapted-source-build"));
            assert_eq!(engine.license, "Apache-2.0");
            assert_eq!(
                engine.patches,
                [
                    "patches/agtx/1.0.4-readonly-observer.patch",
                    "patches/agtx/1.0.4-apache-license.patch"
                ]
            );
            assert_eq!(
                engine.patch_sha256,
                [
                    "13ca1bbb4406eae4406ce8da3f9258a547a907c30d6a39d590d1ab1558cd0ea8",
                    "8cf45fc45ce2e515be4bf07710e71435a754bc53e0a419e3c47d957e3f768980"
                ]
            );
        }
        assert_eq!(agtx.binary, "agtx");
        assert_eq!(observer.binary, "hzr-agtx-observer");
    }
}
