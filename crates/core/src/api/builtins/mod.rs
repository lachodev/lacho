//! Plugins submit themselves. `assemble` only walks that list.

mod files;
mod github;
mod mcp;
mod rest;

use inventory::collect;

use super::registrar::{Built, Registrar};
use crate::extensions::Extensions;

pub struct Plugin {
    pub install: fn(&mut Registrar),
}

collect!(Plugin);

pub fn assemble(extensions: &Extensions) -> Built {
    let mut registrar = Registrar::new();
    for plugin in inventory::iter::<Plugin> {
        (plugin.install)(&mut registrar);
    }
    registrar.finish(extensions)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn builtins_register_themselves() {
        let built = assemble(&Extensions::new());
        let ids: HashSet<_> = built.surface.plugins.iter().map(String::as_str).collect();
        assert_eq!(ids, HashSet::from(["rest", "github", "files", "mcp"]));
        let names: HashSet<_> = built
            .ops
            .iter()
            .map(|op| op.name)
            .chain(built.http.iter().filter_map(|v| v["name"].as_str()))
            .collect();
        assert!(names.contains("system.status"));
        assert!(names.contains("github.get"));
        assert!(names.contains("mcp"));
        assert!(names.contains("deploys.upload"));
        assert!(names.contains("jobs.events"));
    }
}
