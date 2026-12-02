//! 自动更新的应用级偏好：是否自动更新、上次检查时间、已知安装失败的版本。
//! 与 recent.rs 同在应用配置目录，不属于任何项目。
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// 启动时距上次检查超过这么久才再查（运行期间也按这个间隔后台复查）
pub const INTERVAL_MS: u64 = 6 * 3600 * 1000;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Prefs {
    /// 自动更新：后台检查、下载并校验新版本，退出时自动安装（缺省开启；环境变量 CODEBABY_NO_UPDATE_CHECK=1 也可关闭）
    #[serde(default = "yes")]
    pub auto: bool,
    #[serde(default)]
    pub last_check_ms: u64,
    /// 上次安装失败的版本：自动更新不再重试它（出了更新的版本，或手动检查时才再试）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_version: Option<String>,
}

fn yes() -> bool {
    true
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            auto: true,
            last_check_ms: 0,
            failed_version: None,
        }
    }
}

fn file() -> Option<PathBuf> {
    Some(crate::recent::app_dir()?.join("updates.json"))
}

impl Prefs {
    pub fn load() -> Self {
        file()
            .and_then(|f| std::fs::read_to_string(f).ok())
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let Some(f) = file() else { return };
        if let Some(dir) = f.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(t) = serde_json::to_string_pretty(self) {
            let _ = codebaby_core::fsx::write(f, t);
        }
    }

    /// 启动时是否该自动检查
    pub fn auto_due(&self) -> bool {
        self.auto
            && !std::env::var("CODEBABY_NO_UPDATE_CHECK").is_ok_and(|v| !v.is_empty() && v != "0")
            && codebaby_core::history::now_ms().saturating_sub(self.last_check_ms) >= INTERVAL_MS
    }
}
