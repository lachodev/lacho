//! `import { format } from "date-fns"` loads `index.js`, which is `export *` of every
//! function. The bundler parses each of those files to learn that only `format.js`
//! exports `format`. When the package is side-effect free and ships that name as its
//! own export, the import is pointed at that file instead.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

pub fn rewrite(
    code: &str,
    importer: &Path,
    root: &Path,
    cache: &Mutex<HashMap<PathBuf, Arc<HashMap<String, String>>>>,
) -> Option<String> {
    if !code.contains(" from ") && !code.contains(" from\"") && !code.contains(" from'") {
        return None;
    }
    rewrite_source(code, |spec| lookup(importer, root, spec, cache))
}

fn rewrite_source(
    code: &str,
    lookup: impl Fn(&str) -> Option<Arc<HashMap<String, String>>>,
) -> Option<String> {
    let b = code.as_bytes();
    let mut i = 0;
    let mut out = String::new();
    let mut last = 0;
    let mut changed = false;
    while i < b.len() {
        if b[i] == b'"' || b[i] == b'\'' {
            i = skip_string(b, i);
            continue;
        }
        if b[i] == b'`' {
            i = skip_template(b, i);
            continue;
        }
        if b[i] == b'/' && matches!(b.get(i + 1), Some(b'/') | Some(b'*')) {
            i = skip_comment(b, i);
            continue;
        }
        if is_import_stmt(b, i) || is_export_from_stmt(b, i) {
            if let Some(end) = from_stmt_end(b, i) {
                if let Some(new_stmt) = rewrite_stmt(&code[i..end], &lookup) {
                    out.push_str(&code[last..i]);
                    out.push_str(&new_stmt);
                    changed = true;
                    last = end;
                }
                i = end;
                continue;
            }
        }
        i += 1;
    }
    if !changed {
        return None;
    }
    out.push_str(&code[last..]);
    Some(out)
}

fn lookup(
    importer: &Path,
    root: &Path,
    spec: &str,
    cache: &Mutex<HashMap<PathBuf, Arc<HashMap<String, String>>>>,
) -> Option<Arc<HashMap<String, String>>> {
    let name = bare_package(spec)?;
    let json = find_package_json(root, importer, name)?;
    if let Some(hit) = cache.lock().unwrap().get(&json) {
        return (!hit.is_empty()).then(|| hit.clone());
    }
    let map = Arc::new(package_redirects(&json, spec));
    cache.lock().unwrap().insert(json, map.clone());
    (!map.is_empty()).then_some(map)
}

fn bare_package(spec: &str) -> Option<&str> {
    if spec.is_empty() || spec.starts_with('.') || spec.starts_with('/') || spec.contains(':') {
        return None;
    }
    if let Some(rest) = spec.strip_prefix('@') {
        let mut parts = rest.split('/');
        let scope = parts.next()?;
        let name = parts.next()?;
        if parts.next().is_some() || scope.is_empty() || name.is_empty() {
            return None;
        }
        return Some(spec);
    }
    (!spec.contains('/')).then_some(spec)
}

fn find_package_json(root: &Path, importer: &Path, name: &str) -> Option<PathBuf> {
    let mut dir = importer.parent()?.to_path_buf();
    loop {
        let candidate = dir.join("node_modules").join(name).join("package.json");
        if candidate.is_file() {
            return Some(candidate);
        }
        if dir == root || !dir.pop() {
            return None;
        }
    }
}

fn package_redirects(pkg_json: &Path, spec: &str) -> HashMap<String, String> {
    let Ok(text) = std::fs::read_to_string(pkg_json) else {
        return HashMap::new();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return HashMap::new();
    };
    if !side_effect_free(&value) {
        return HashMap::new();
    }
    let Some(exports) = value.get("exports").and_then(|e| e.as_object()) else {
        return HashMap::new();
    };
    let mut out = HashMap::new();
    for (key, target) in exports {
        let Some(sub) = key.strip_prefix("./") else {
            continue;
        };
        if sub.is_empty() || sub.contains('/') || sub.contains('*') || sub == "package.json" {
            continue;
        }
        if !import_target_is_js(target) {
            continue;
        }
        out.insert(sub.to_string(), format!("{spec}/{sub}"));
    }
    out
}

fn side_effect_free(value: &serde_json::Value) -> bool {
    match value.get("sideEffects") {
        Some(serde_json::Value::Bool(false)) => true,
        Some(serde_json::Value::Array(items)) => items.is_empty(),
        _ => false,
    }
}

fn import_target_is_js(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::String(s) => is_js(s),
        serde_json::Value::Object(map) => {
            if let Some(import) = map.get("import") {
                return import_target_is_js(import);
            }
            if let Some(default) = map.get("default") {
                return import_target_is_js(default);
            }
            false
        }
        _ => false,
    }
}

fn is_js(spec: &str) -> bool {
    let path = spec.split(['?', '#']).next().unwrap_or(spec);
    matches!(
        path.rsplit('.').next(),
        Some("js" | "mjs" | "cjs" | "jsx" | "ts" | "tsx" | "mts")
    )
}

struct Name<'a> {
    imported: &'a str,
    local: &'a str,
    is_type: bool,
}

fn rewrite_stmt(
    stmt: &str,
    mut lookup: impl FnMut(&str) -> Option<Arc<HashMap<String, String>>>,
) -> Option<String> {
    let trimmed = stmt.trim();
    if trimmed.starts_with("import type") || trimmed.starts_with("export type") {
        return None;
    }
    if trimmed.contains("* as")
        || trimmed
            .strip_prefix("export")
            .is_some_and(|rest| rest.trim_start().starts_with('*'))
    {
        return None;
    }
    if trimmed.contains(" with ") || trimmed.contains(" assert ") {
        return None;
    }
    let (head, after_from) = split_from(trimmed)?;
    let (spec, quote) = parse_quoted(after_from)?;
    let redirects = lookup(spec)?;
    let brace_start = head.find('{')?;
    let brace_end = head.rfind('}')?;
    let default_name = default_binding(&head[..brace_start]);
    let names = specifiers(&head[brace_start + 1..brace_end])?;
    let export = trimmed.starts_with("export");
    let mut stay = Vec::new();
    let mut go: Vec<(Name<'_>, &str)> = Vec::new();
    for name in names {
        if !name.is_type {
            if let Some(dest) = redirects.get(name.imported) {
                go.push((name, dest.as_str()));
                continue;
            }
        }
        stay.push(name);
    }
    if go.is_empty() {
        return None;
    }
    let mut lines = Vec::new();
    if default_name.is_some() || !stay.is_empty() {
        lines.push(rebuild(export, default_name, &stay, spec, quote));
    }
    for (name, dest) in go {
        lines.push(rebuild(export, None, &[name], dest, quote));
    }
    Some(lines.join("\n"))
}

fn default_binding(head: &str) -> Option<&str> {
    let rest = head.trim().strip_prefix("import")?.trim();
    let rest = rest.trim_end_matches(',').trim();
    is_ident_str(rest).then_some(rest)
}

fn specifiers(inner: &str) -> Option<Vec<Name<'_>>> {
    let mut out = Vec::new();
    for part in inner.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (is_type, part) = match part.strip_prefix("type ") {
            Some(rest) => (true, rest.trim()),
            None => (false, part),
        };
        let (imported, local) = match part.split_once(" as ") {
            Some((imported, local)) => (imported.trim(), local.trim()),
            None => (part, part),
        };
        if !is_ident_str(imported) || !is_ident_str(local) {
            return None;
        }
        out.push(Name {
            imported,
            local,
            is_type,
        });
    }
    Some(out)
}

fn rebuild(
    export: bool,
    default_name: Option<&str>,
    names: &[Name<'_>],
    spec: &str,
    quote: char,
) -> String {
    let kw = if export { "export" } else { "import" };
    let mut body = String::new();
    if let Some(name) = default_name {
        body.push_str(name);
        if !names.is_empty() {
            body.push_str(", ");
        }
    }
    if !names.is_empty() {
        body.push('{');
        for (i, name) in names.iter().enumerate() {
            if i > 0 {
                body.push(',');
            }
            body.push(' ');
            if name.is_type {
                body.push_str("type ");
            }
            body.push_str(name.imported);
            if name.imported != name.local {
                body.push_str(" as ");
                body.push_str(name.local);
            }
        }
        body.push_str(" }");
    }
    format!("{kw} {body} from {quote}{spec}{quote};")
}

fn is_ident_str(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c == '_' || c == '$' || c.is_ascii_alphabetic() => {}
        _ => return false,
    }
    chars.all(|c| c == '_' || c == '$' || c.is_ascii_alphanumeric())
}

fn split_from(stmt: &str) -> Option<(&str, &str)> {
    let b = stmt.as_bytes();
    let mut i = 0;
    let mut depth = 0i32;
    while i < b.len() {
        match b[i] {
            b'{' => depth += 1,
            b'}' => depth -= 1,
            _ if depth == 0 && is_keyword_at(b, i, b"from") => {
                return Some((&stmt[..i], &stmt[i + 4..]));
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn parse_quoted(s: &str) -> Option<(&str, char)> {
    let s = s.trim_start();
    let mut chars = s.chars();
    let quote = chars.next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let rest = chars.as_str();
    let end = rest.find(quote)?;
    let spec = &rest[..end];
    if spec.contains('\\') {
        return None;
    }
    Some((spec, quote))
}

fn from_stmt_end(b: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    let mut depth = 0i32;
    let mut expect_spec = false;
    let mut saw_spec = false;
    while i < b.len() {
        if b[i] == b'"' || b[i] == b'\'' {
            if expect_spec && depth == 0 {
                saw_spec = true;
                expect_spec = false;
            }
            i = skip_string(b, i);
            continue;
        }
        if b[i] == b'`' {
            i = skip_template(b, i);
            continue;
        }
        if b[i] == b'/' && matches!(b.get(i + 1), Some(b'/') | Some(b'*')) {
            i = skip_comment(b, i);
            continue;
        }
        match b[i] {
            b'{' | b'(' | b'[' => {
                depth += 1;
                i += 1;
            }
            b'}' | b')' | b']' => {
                depth -= 1;
                i += 1;
            }
            b';' if depth == 0 => return saw_spec.then_some(i + 1),
            b'\n' if depth == 0 && saw_spec => return Some(i),
            _ if depth == 0 && !expect_spec && is_keyword_at(b, i, b"from") => {
                expect_spec = true;
                i += 4;
            }
            _ => i += 1,
        }
    }
    saw_spec.then_some(b.len())
}

fn is_import_stmt(b: &[u8], i: usize) -> bool {
    if !is_keyword_at(b, i, b"import") {
        return false;
    }
    matches!(
        b.get(i + 6),
        Some(b' ' | b'\t' | b'\n' | b'\r' | b'{' | b'*' | b'"' | b'\'' | b'_' | b'$')
    ) || b.get(i + 6).is_some_and(|c| c.is_ascii_alphabetic())
}

fn is_export_from_stmt(b: &[u8], i: usize) -> bool {
    if !is_keyword_at(b, i, b"export") {
        return false;
    }
    let mut n = i + 6;
    while n < b.len() && b[n].is_ascii_whitespace() {
        n += 1;
    }
    matches!(b.get(n), Some(b'{' | b'*'))
}

fn is_keyword_at(b: &[u8], i: usize, kw: &[u8]) -> bool {
    let Some(end) = i.checked_add(kw.len()) else {
        return false;
    };
    if end > b.len() || &b[i..end] != kw {
        return false;
    }
    if i > 0 && is_ident_byte(b[i - 1]) {
        return false;
    }
    !b.get(end).is_some_and(|c| is_ident_byte(*c))
}

fn is_ident_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'$'
}

fn skip_string(b: &[u8], i: usize) -> usize {
    let quote = b[i];
    let mut i = i + 1;
    while i < b.len() {
        if b[i] == b'\\' {
            i = (i + 2).min(b.len());
            continue;
        }
        if b[i] == quote {
            return i + 1;
        }
        i += 1;
    }
    b.len()
}

fn skip_comment(b: &[u8], i: usize) -> usize {
    if b.get(i + 1) == Some(&b'/') {
        b.iter()
            .skip(i + 2)
            .position(|c| *c == b'\n')
            .map(|n| i + 2 + n)
            .unwrap_or(b.len())
    } else {
        let mut i = i + 2;
        while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
            i += 1;
        }
        (i + 2).min(b.len())
    }
}

fn skip_template(b: &[u8], i: usize) -> usize {
    let mut i = i + 1;
    while i < b.len() {
        if b[i] == b'\\' {
            i = (i + 2).min(b.len());
            continue;
        }
        if b[i] == b'`' {
            return i + 1;
        }
        if b[i] == b'$' && b.get(i + 1) == Some(&b'{') {
            i = skip_braces(b, i + 1);
            continue;
        }
        i += 1;
    }
    b.len()
}

fn skip_braces(b: &[u8], open: usize) -> usize {
    let mut i = open + 1;
    let mut depth = 1i32;
    while i < b.len() && depth > 0 {
        if b[i] == b'"' || b[i] == b'\'' {
            i = skip_string(b, i);
            continue;
        }
        if b[i] == b'`' {
            i = skip_template(b, i);
            continue;
        }
        if b[i] == b'/' && matches!(b.get(i + 1), Some(b'/') | Some(b'*')) {
            i = skip_comment(b, i);
            continue;
        }
        if b[i] == b'{' {
            depth += 1;
        } else if b[i] == b'}' {
            depth -= 1;
        }
        i += 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(spec: &str) -> Option<Arc<HashMap<String, String>>> {
        if spec != "date-fns" {
            return None;
        }
        let mut m = HashMap::new();
        m.insert("format".into(), "date-fns/format".into());
        m.insert("addDays".into(), "date-fns/addDays".into());
        Some(Arc::new(m))
    }

    fn run(code: &str) -> String {
        rewrite_stmt(code, map).unwrap_or_else(|| code.to_string())
    }

    #[test]
    fn points_a_named_import_at_its_file() {
        assert_eq!(
            run(r#"import { format } from "date-fns";"#),
            r#"import { format } from "date-fns/format";"#
        );
    }

    #[test]
    fn splits_a_mixed_import() {
        assert_eq!(
            run(r#"import { format, missing } from "date-fns";"#),
            "import { missing } from \"date-fns\";\nimport { format } from \"date-fns/format\";"
        );
    }

    #[test]
    fn keeps_the_local_name() {
        assert_eq!(
            run(r#"import { format as fmt, addDays } from 'date-fns'"#),
            "import { format as fmt } from 'date-fns/format';\nimport { addDays } from 'date-fns/addDays';"
        );
    }

    #[test]
    fn leaves_namespaces_and_other_packages() {
        let ns = r#"import * as df from "date-fns";"#;
        assert_eq!(run(ns), ns);
        let react = r#"import { useState } from "react";"#;
        assert_eq!(run(react), react);
    }

    #[test]
    fn does_not_rewrite_a_string_or_a_later_function() {
        let code = "const s = \"import { format } from \\\"date-fns\\\"\";\nexport function f() { return 1; }\nimport { format } from \"date-fns\";\n";
        let out = rewrite_source(code, map).unwrap();
        assert!(out.contains("import { format } from \"date-fns/format\";"));
        assert!(out.contains("\\\"date-fns\\\""));
        assert!(out.contains("export function f()"));
    }

    #[test]
    fn reads_subpath_exports_from_a_side_effect_free_package() {
        let dir = std::env::temp_dir().join(format!("lacho-barrel-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let json = dir.join("package.json");
        std::fs::write(
            &json,
            r#"{"name":"date-fns","sideEffects":false,"exports":{"./format":{"import":{"types":"./format.d.ts","default":"./format.js"}},"./locale/en-US":"./locale/en-US.js"}}"#,
        )
        .unwrap();
        let map = package_redirects(&json, "date-fns");
        assert_eq!(
            map.get("format").map(String::as_str),
            Some("date-fns/format")
        );
        assert!(map.get("locale/en-US").is_none());
        std::fs::write(
            &json,
            r#"{"name":"date-fns","sideEffects":true,"exports":{"./format":"./format.js"}}"#,
        )
        .unwrap();
        assert!(package_redirects(&json, "date-fns").is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
