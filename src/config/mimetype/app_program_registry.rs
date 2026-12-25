use std::collections::HashMap;

use crate::config::{
    mimetype::{application_list_raw::AppProgramRegistryRaw, ExtensionAppList, MimetypeAppList},
    AppPersistentConfig, ConfigType,
};
use crate::constants::config::DEFAULT_MIMETYPE_CONFIG;
use crate::error::{AppError, AppErrorCode, AppResult};

/// Programs to open a file with, keyed by file extension.
pub type ExtensionRegistry = HashMap<String, ExtensionAppList>;
/// Programs to open a file with, keyed by MIME type.
pub type MimetypeRegistry = HashMap<String, MimetypeAppList>;

/// Resolved `open_with` program lists for every configured file extension and MIME type, with
/// class-based inheritance already flattened in.
#[derive(Debug)]
pub struct AppProgramRegistry {
    //    pub _class: HashMap<String, Vec<ProgramEntry>>,
    pub extension: ExtensionRegistry,
    pub mimetype: MimetypeRegistry,
}

impl AppProgramRegistry {
    /// Parses the built-in default `mimetype.toml`, returning an error only if it's malformed.
    pub fn try_default() -> AppResult<Self> {
        let value: AppProgramRegistryRaw =
            toml::from_str(DEFAULT_MIMETYPE_CONFIG).map_err(|err| {
                let error_msg = "Failed to parse default config";
                tracing::error!(?err, "{error_msg}");
                AppError::new(AppErrorCode::DefaultConfigParse, error_msg.to_string())
            })?;
        Ok(Self::from(value))
    }

    /// Returns the configured programs to open files with extension `extension`.
    pub fn app_list_for_ext(&self, extension: &str) -> Option<&ExtensionAppList> {
        self.extension.get(extension)
    }

    /// Returns the configured programs to open files of MIME type `mimetype`.
    pub fn app_list_for_mimetype(&self, mimetype: &str) -> Option<&MimetypeAppList> {
        self.mimetype.get(mimetype)
    }
}

impl std::default::Default for AppProgramRegistry {
    fn default() -> Self {
        // This should not fail.
        // If it fails then there is a (syntax) error in the default config file
        Self::try_default().unwrap()
    }
}

impl From<AppProgramRegistryRaw> for AppProgramRegistry {
    fn from(value: AppProgramRegistryRaw) -> Self {
        let mut extension = ExtensionRegistry::new();
        for (ext, app_list) in value._extension {
            let class = app_list.parent();
            let mut combined_app_list: ExtensionAppList = value
                ._class
                .get(class)
                .map(|v| (*v).clone())
                .unwrap_or_default();
            combined_app_list.extend_from_slice(app_list.app_list());

            extension.insert(ext, combined_app_list);
        }

        let mut mimetype = MimetypeRegistry::new();
        for (ttype, data) in value._mimetype {
            let class = data.parent();
            let mut combined_app_list: ExtensionAppList = value
                ._class
                .get(class)
                .map(|v| (*v).clone())
                .unwrap_or_default();
            combined_app_list.extend_from_slice(data.app_list());

            let subtypes = data
                .subtype
                .unwrap_or_default()
                .into_iter()
                .map(|(k, v)| (k, v.app_list))
                .collect();
            let app_list = MimetypeAppList::new(combined_app_list, subtypes);
            mimetype.insert(ttype, app_list);
        }

        Self {
            extension,
            mimetype,
        }
    }
}

impl AppPersistentConfig for AppProgramRegistry {
    type Raw = AppProgramRegistryRaw;

    fn get_type() -> ConfigType {
        ConfigType::Mimetype
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_registry_uses_embedded_mimetype_config() {
        let registry = AppProgramRegistry::default();

        let jpg = registry
            .app_list_for_ext("jpg")
            .expect("default config should map jpg");
        assert!(!jpg.is_empty());

        let text = registry
            .app_list_for_mimetype("text")
            .expect("default config should map text/*");
        assert!(!text.app_list.is_empty());
        assert_eq!(
            ConfigType::Mimetype.embedded_config(),
            Some(DEFAULT_MIMETYPE_CONFIG)
        );
    }

    #[test]
    fn empty_user_config_does_not_fall_back_to_default() {
        let raw: AppProgramRegistryRaw = toml::from_str("").unwrap();
        let registry = AppProgramRegistry::from(raw);

        assert!(registry.extension.is_empty());
        assert!(registry.mimetype.is_empty());
    }
}
