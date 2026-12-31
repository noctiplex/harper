use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Integration {
    pub bundle_id: String,
    pub enabled: bool,
}

impl Integration {
    /// The configured entry for a running app.
    ///
    /// Windows apps are identified by their full path, and many of them (Discord, Claude, anything
    /// from the Microsoft Store) move to a new versioned folder with every update. An exact match
    /// wins; otherwise the program's file name decides.
    pub fn find<'a>(integrations: &'a [Self], bundle_id: &str) -> Option<&'a Self> {
        integrations
            .iter()
            .find(|item| item.bundle_id == bundle_id)
            .or_else(|| {
                if !cfg!(target_os = "windows") {
                    return None;
                }
                let name = program_name(bundle_id)?;
                integrations
                    .iter()
                    .find(|item| program_name(&item.bundle_id).as_ref() == Some(&name))
            })
    }

    pub fn curated_integrations() -> Vec<Self> {
        #[cfg(target_os = "macos")]
        let integrations = [
            "com.apple.TextEdit",
            "com.apple.mail",
            "com.apple.MobileSMS",
            "com.apple.Notes",
            "com.tinyspeck.slackmacgap",
            "com.hnc.Discord",
            "ru.keepcoder.Telegram",
            "com.bloombuilt.dayone-mac",
            "app.coffee.mac",
        ];

        #[cfg(target_os = "windows")]
        let integrations: [&str; 0] = [];

        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let integrations: [&str; 0] = [];

        integrations
            .into_iter()
            .map(|bundle_id| Integration {
                bundle_id: bundle_id.to_string(),
                // Onboarding teaches users to enable integrations by enabling TextEdit,
                // so it starts disabled while the other curated integrations start enabled.
                enabled: bundle_id != "com.apple.TextEdit",
            })
            .collect()
    }
}

/// The lowercase file name at the end of a Windows program path.
fn program_name(path: &str) -> Option<String> {
    let name = path.rsplit(['\\', '/']).next()?.trim();
    (!name.is_empty()).then(|| name.to_lowercase())
}

#[cfg(test)]
mod program_name_tests {
    use super::program_name;

    #[test]
    fn versioned_folders_do_not_change_the_program_name() {
        let old = r"C:\Users\me\AppData\Local\Discord\app-1.0.1\Discord.exe";
        let new = r"C:\Users\me\AppData\Local\Discord\app-1.0.2\discord.exe";
        assert_eq!(program_name(old), program_name(new));
        assert_eq!(program_name(old).as_deref(), Some("discord.exe"));
        assert_eq!(program_name(r"C:\folder\"), None);
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::Integration;

    #[test]
    fn telegram_is_enabled_by_default() {
        assert!(
            Integration::curated_integrations()
                .iter()
                .any(|integration| {
                    integration.bundle_id == "ru.keepcoder.Telegram" && integration.enabled
                })
        );
    }
}
