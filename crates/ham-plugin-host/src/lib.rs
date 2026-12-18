use ham_plugin_api::SyncPlugin;
use std::collections::HashMap;
use std::sync::Arc;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum PluginHostError {
    #[error("plugin `{0}` not found")]
    NotFound(String),
}

#[derive(Default)]
pub struct PluginRegistry {
    plugins: HashMap<String, Arc<dyn SyncPlugin>>,
}

impl PluginRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, plugin: Arc<dyn SyncPlugin>) {
        let id = plugin.manifest().id.clone();
        self.plugins.insert(id, plugin);
    }

    pub fn get(&self, plugin_id: &str) -> Result<Arc<dyn SyncPlugin>, PluginHostError> {
        self.plugins
            .get(plugin_id)
            .cloned()
            .ok_or_else(|| PluginHostError::NotFound(plugin_id.to_string()))
    }
}
