//! What plugins registered. The host stores this and does not name a plugin.

use std::collections::HashMap;
use std::sync::Arc;

/// `left` and `right` are the two strings the caller chose to pass.
pub type Interceptor = Arc<dyn Fn(&str, &str) -> Result<(), String> + Send + Sync>;

pub type HookMap = HashMap<String, Vec<Interceptor>>;

#[derive(Clone, Debug, Default)]
pub struct Surface {
    pub plugins: Vec<String>,
    pub ui: Vec<UiContribution>,
}

/// A UI slot a plugin filled. `source` is whatever the plugin handed over
/// (a component name, a path, a URL). The host does not interpret it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiContribution {
    pub slot: String,
    pub source: String,
}
