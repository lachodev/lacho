//! `import.meta.glob("./dir/*.ts")` is resolved while the bundle is built.
//! The call becomes an object. Each matching path is a key, and the value
//! is `import()` of that file. The pattern comes from the file that wrote
//! the call. `*` stays in one folder, `**` walks down, and `{a,b}` lists
//! both endings. `node_modules` and `.git` are skipped unless the pattern
//! names them.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail};

struct Call {
    start: usize,
    end: usize,
    patterns: Vec<(bool, String)>,
    eager: bool,
    import_name: Option<String>,
    query: String,
}

struct Hit {
    abs: PathBuf,
    key: String,
    spec: String,
}

pub fn expand(code: &str, file: &Path, root: &Path) -> anyhow::Result<Option<String>> {
    if !code.contains("import.meta.glob") {
        return Ok(None);
    }
    let calls = find_calls(code).map_err(|e| anyhow!("{e} ({})", file.display()))?;
    if calls.is_empty() {
        return Ok(None);
    }
    let mut imports = Vec::new();
    let mut rendered = Vec::with_capacity(calls.len());
    for call in &calls {
        rendered.push(render_call(call, file, root, &mut imports)?);
    }
    let mut out = code.to_string();
    for (call, replacement) in calls.iter().zip(rendered).rev() {
        out.replace_range(call.start..call.end, &replacement);
    }
    if !imports.is_empty() {
        let at = prologue_end(&out);
        let mut block = imports.join("\n");
        block.push('\n');
        out.insert_str(at, &block);
    }
    Ok(Some(out))
}

fn render_call(
    call: &Call,
    file: &Path,
    root: &Path,
    imports: &mut Vec<String>,
) -> anyhow::Result<String> {
    let mut positive = Vec::new();
    let mut negative = HashSet::new();
    for (neg, pattern) in &call.patterns {
        for alt in expand_braces(pattern) {
            let found = list(file, root, &alt)?;
            if *neg {
                negative.extend(found.into_iter().map(|h| h.abs));
            } else {
                positive.extend(found);
            }
        }
    }
    let mut hits = BTreeMap::new();
    for hit in positive {
        if negative.contains(&hit.abs) {
            continue;
        }
        hits.entry(hit.key).or_insert((hit.spec, hit.abs));
    }
    let mut body = String::from("({");
    for (i, (key, (spec, _))) in hits.iter().enumerate() {
        if i > 0 {
            body.push(',');
        }
        let spec = if call.query.is_empty() {
            spec.clone()
        } else {
            format!("{spec}{}", call.query)
        };
        body.push_str(&js_string(key));
        body.push(':');
        body.push_str(&value_expr(&spec, call, imports));
    }
    body.push_str("})");
    Ok(body)
}

fn value_expr(spec: &str, call: &Call, imports: &mut Vec<String>) -> String {
    let spec_lit = js_string(spec);
    if call.eager {
        let bind = format!("__lacho_glob_{}", imports.len());
        imports.push(format!("import * as {bind} from {spec_lit};"));
        member(&bind, call.import_name.as_deref())
    } else {
        let imported = format!("import({spec_lit})");
        match call.import_name.as_deref() {
            Some(name) => format!("() => {imported}.then(m => {})", member("m", Some(name))),
            None => format!("() => {imported}"),
        }
    }
}

fn member(base: &str, name: Option<&str>) -> String {
    match name {
        None => base.to_string(),
        Some(name) if is_ident(name) => format!("{base}.{name}"),
        Some(name) => format!("{base}[{}]", js_string(name)),
    }
}

fn list(file: &Path, root: &Path, pattern: &str) -> anyhow::Result<Vec<Hit>> {
    let pattern = pattern.trim();
    if pattern.is_empty() {
        bail!("import.meta.glob pattern is empty ({})", file.display());
    }
    if pattern.contains("${") {
        bail!(
            "import.meta.glob pattern `{pattern}` is not static ({})",
            file.display()
        );
    }
    let root = canonical(root);
    let file = canonical(file);
    let importer = file
        .parent()
        .ok_or_else(|| anyhow!("import.meta.glob in {}", file.display()))?
        .to_path_buf();
    let (base, absolute): (&Path, bool) = if pattern.starts_with('/') {
        (&root, true)
    } else if pattern.starts_with("./")
        || pattern.starts_with("../")
        || (!pattern.contains(':') && !pattern.starts_with('@'))
    {
        (&importer, false)
    } else {
        bail!(
            "import.meta.glob pattern `{pattern}` has to be relative to the file or start with / ({})",
            file.display()
        );
    };
    let rest = if absolute {
        pattern.trim_start_matches('/')
    } else {
        pattern.trim_start_matches("./")
    };
    let parts: Vec<String> = rest
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .map(|s| s.to_string())
        .collect();
    if parts.is_empty() {
        bail!(
            "import.meta.glob pattern `{pattern}` is empty ({})",
            file.display()
        );
    }
    let mut files = Vec::new();
    walk(base, &root, &parts, &mut files);
    let mut hits = Vec::new();
    for abs in files {
        let spec = relative_posix(&importer, &abs);
        let key = if absolute {
            format!("/{}", relative_posix(&root, &abs).trim_start_matches("./"))
        } else {
            spec.clone()
        };
        hits.push(Hit { abs, key, spec });
    }
    Ok(hits)
}

fn walk(dir: &Path, root: &Path, parts: &[String], out: &mut Vec<PathBuf>) {
    if parts.is_empty() || !dir.starts_with(root) {
        return;
    }
    let part = &parts[0];
    let rest = &parts[1..];
    if part == "**" {
        if rest.is_empty() {
            collect_all(dir, root, out);
        } else {
            walk(dir, root, rest, out);
            let Ok(rd) = std::fs::read_dir(dir) else {
                return;
            };
            for ent in rd.flatten() {
                let name = ent.file_name();
                let name = name.to_string_lossy();
                if name.starts_with('.') || ignored(&name) {
                    continue;
                }
                let path = ent.path();
                if path.is_dir() {
                    walk(&path, root, parts, out);
                }
            }
        }
        return;
    }
    if part == ".." {
        if let Some(parent) = dir.parent() {
            walk(parent, root, rest, out);
        }
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for ent in rd.flatten() {
        let name = ent.file_name().to_string_lossy().into_owned();
        if ignored(&name) && part != &name {
            continue;
        }
        if !segment_match(part, &name) {
            continue;
        }
        let path = ent.path();
        if rest.is_empty() {
            if path.is_file() {
                out.push(path);
            }
        } else if path.is_dir() {
            walk(&path, root, rest, out);
        }
    }
}

fn collect_all(dir: &Path, root: &Path, out: &mut Vec<PathBuf>) {
    if !dir.starts_with(root) {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for ent in rd.flatten() {
        let name = ent.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || ignored(&name) {
            continue;
        }
        let path = ent.path();
        if path.is_dir() {
            collect_all(&path, root, out);
        } else if path.is_file() {
            out.push(path);
        }
    }
}

fn canonical(path: &Path) -> PathBuf {
    if let Ok(real) = std::fs::canonicalize(path) {
        return real;
    }
    match path.parent() {
        Some(parent) => canonical(parent).join(path.file_name().unwrap_or_default()),
        None => path.to_path_buf(),
    }
}

fn ignored(name: &str) -> bool {
    name == "node_modules" || name == ".git"
}

fn segment_match(pat: &str, name: &str) -> bool {
    if name.starts_with('.') && !pat.starts_with('.') {
        return false;
    }
    glob_eq(pat.as_bytes(), name.as_bytes())
}

fn glob_eq(pat: &[u8], name: &[u8]) -> bool {
    let mut pi = 0;
    let mut ni = 0;
    let mut star_p = None;
    let mut star_n = 0;
    while ni < name.len() {
        if pi < pat.len() && (pat[pi] == b'?' || pat[pi] == name[ni]) {
            pi += 1;
            ni += 1;
        } else if pi < pat.len() && pat[pi] == b'*' {
            star_p = Some(pi);
            star_n = ni;
            pi += 1;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_n += 1;
            ni = star_n;
        } else {
            return false;
        }
    }
    while pi < pat.len() && pat[pi] == b'*' {
        pi += 1;
    }
    pi == pat.len()
}

fn expand_braces(pattern: &str) -> Vec<String> {
    let Some(open) = pattern.find('{') else {
        return vec![pattern.to_string()];
    };
    let Some(rel) = pattern[open + 1..].find('}') else {
        return vec![pattern.to_string()];
    };
    let close = open + 1 + rel;
    let inner = &pattern[open + 1..close];
    if !inner.contains(',') {
        return vec![pattern.to_string()];
    }
    let mut out = Vec::new();
    for alt in inner.split(',') {
        let mut next = String::new();
        next.push_str(&pattern[..open]);
        next.push_str(alt);
        next.push_str(&pattern[close + 1..]);
        out.extend(expand_braces(&next));
    }
    out
}

fn relative_posix(from_dir: &Path, target: &Path) -> String {
    let from: Vec<_> = from_dir.components().collect();
    let to: Vec<_> = target.components().collect();
    let mut i = 0;
    while i < from.len() && i < to.len() && from[i] == to[i] {
        i += 1;
    }
    let mut parts = Vec::new();
    for _ in i..from.len() {
        parts.push("..".to_string());
    }
    for c in &to[i..] {
        parts.push(c.as_os_str().to_string_lossy().into_owned());
    }
    if parts.is_empty() {
        return ".".into();
    }
    let joined = parts.join("/");
    if joined.starts_with('.') {
        joined
    } else {
        format!("./{joined}")
    }
}

fn find_calls(code: &str) -> Result<Vec<Call>, String> {
    let mut calls = Vec::new();
    scan(code, 0, false, &mut calls)?;
    Ok(calls)
}

fn scan(
    code: &str,
    mut i: usize,
    stop_brace: bool,
    calls: &mut Vec<Call>,
) -> Result<usize, String> {
    let bytes = code.as_bytes();
    let mut depth = usize::from(stop_brace);
    while i < bytes.len() {
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i = code[i..].find('\n').map(|n| i + n + 1).unwrap_or(code.len());
            continue;
        }
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i = code[i + 2..]
                .find("*/")
                .map(|n| i + 2 + n + 2)
                .unwrap_or(code.len());
            continue;
        }
        if bytes[i] == b'\'' || bytes[i] == b'"' {
            i = end_string(code, i)?;
            continue;
        }
        if bytes[i] == b'`' {
            i = scan_template(code, i, calls)?;
            continue;
        }
        if stop_brace && bytes[i] == b'{' {
            depth += 1;
            i += 1;
            continue;
        }
        if stop_brace && bytes[i] == b'}' {
            depth -= 1;
            i += 1;
            if depth == 0 {
                return Ok(i);
            }
            continue;
        }
        if let Some(kind) = glob_at(code, i) {
            if call_follows(code, kind.end) {
                let call = parse_call(code, i, kind)?;
                i = call.end;
                calls.push(call);
            } else {
                i = kind.end;
            }
            continue;
        }
        i += 1;
    }
    Ok(i)
}

fn scan_template(code: &str, i: usize, calls: &mut Vec<Call>) -> Result<usize, String> {
    let bytes = code.as_bytes();
    let mut j = i + 1;
    while j < bytes.len() {
        if bytes[j] == b'\\' {
            j += 1;
            if j < bytes.len() {
                j += 1;
            }
            continue;
        }
        if bytes[j] == b'`' {
            return Ok(j + 1);
        }
        if bytes[j] == b'$' && j + 1 < bytes.len() && bytes[j + 1] == b'{' {
            j = scan(code, j + 2, true, calls)?;
            continue;
        }
        j += 1;
    }
    Ok(code.len())
}

struct Kind {
    end: usize,
    eager: bool,
}

fn call_follows(code: &str, end: usize) -> bool {
    let mut i = skip_ws_comments(code, end);
    let bytes = code.as_bytes();
    if i < bytes.len() && bytes[i] == b'<' {
        i = match skip_angles(code, i) {
            Ok(n) => skip_ws_comments(code, n),
            Err(_) => return false,
        };
    }
    i < bytes.len() && bytes[i] == b'('
}

fn glob_at(code: &str, i: usize) -> Option<Kind> {
    const GLOB: &str = "import.meta.glob";
    if !code[i..].starts_with(GLOB) {
        return None;
    }
    if i > 0 {
        let prev = code[..i].chars().next_back()?;
        if prev == '_' || prev.is_ascii_alphanumeric() {
            return None;
        }
    }
    let mut end = i + GLOB.len();
    let mut eager = false;
    if code[end..].starts_with("Eager") {
        end += "Eager".len();
        eager = true;
    }
    let next = code[end..].chars().next();
    if next.is_some_and(|c| c == '_' || c.is_ascii_alphanumeric()) {
        return None;
    }
    Some(Kind { end, eager })
}

fn parse_call(code: &str, start: usize, kind: Kind) -> Result<Call, String> {
    let mut i = skip_ws_comments(code, kind.end);
    let bytes = code.as_bytes();
    if i < bytes.len() && bytes[i] == b'<' {
        i = skip_angles(code, i)?;
        i = skip_ws_comments(code, i);
    }
    if i >= bytes.len() || bytes[i] != b'(' {
        return Err("import.meta.glob needs a static string pattern".into());
    }
    i += 1;
    let (patterns, next) = parse_patterns(code, i)?;
    i = skip_ws_comments(code, next);
    let mut eager = kind.eager;
    let mut import_name = None;
    let mut query = String::new();
    if i < code.len() && code.as_bytes()[i] == b',' {
        i += 1;
        i = skip_ws_comments(code, i);
        let (opts, next) = parse_options(&code[i..])?;
        i += next;
        if let Some(flag) = opts.eager {
            eager = flag;
        }
        import_name = opts.import_name;
        query = opts.query;
    }
    i = skip_ws_comments(code, i);
    if i >= code.len() || code.as_bytes()[i] != b')' {
        return Err("import.meta.glob call is not closed".into());
    }
    Ok(Call {
        start,
        end: i + 1,
        patterns,
        eager,
        import_name,
        query,
    })
}

fn parse_patterns(code: &str, mut i: usize) -> Result<(Vec<(bool, String)>, usize), String> {
    i = skip_ws_comments(code, i);
    if code[i..].starts_with('[') {
        i += 1;
        let mut pats = Vec::new();
        loop {
            i = skip_ws_comments(code, i);
            if code[i..].starts_with(']') {
                return Ok((pats, i + 1));
            }
            let (text, n) = parse_string(&code[i..])
                .map_err(|_| "import.meta.glob list needs string patterns".to_string())?;
            i += n;
            push_pattern(&mut pats, &text)?;
            i = skip_ws_comments(code, i);
            if code[i..].starts_with(',') {
                i += 1;
                continue;
            }
            i = skip_ws_comments(code, i);
            if code[i..].starts_with(']') {
                return Ok((pats, i + 1));
            }
            return Err("import.meta.glob list needs string patterns".into());
        }
    }
    let (text, n) = parse_string(&code[i..])
        .map_err(|_| "import.meta.glob needs a static string pattern".to_string())?;
    let mut pats = Vec::new();
    push_pattern(&mut pats, &text)?;
    Ok((pats, i + n))
}

fn push_pattern(pats: &mut Vec<(bool, String)>, text: &str) -> Result<(), String> {
    let text = text.trim();
    let (neg, pat) = text
        .strip_prefix('!')
        .map(|rest| (true, rest.trim()))
        .unwrap_or((false, text));
    if pat.is_empty() {
        return Err("import.meta.glob pattern is empty".into());
    }
    pats.push((neg, pat.to_string()));
    Ok(())
}

struct Opts {
    eager: Option<bool>,
    import_name: Option<String>,
    query: String,
}

fn parse_options(code: &str) -> Result<(Opts, usize), String> {
    if !code.starts_with('{') {
        return Err("import.meta.glob options must be an object".into());
    }
    let end = skip_balanced(code, 0, b'{', b'}')?;
    let mut opts = Opts {
        eager: None,
        import_name: None,
        query: String::new(),
    };
    let body = &code[1..end - 1];
    let bytes = body.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        i = skip_ws_comments(body, i);
        if i >= bytes.len() {
            break;
        }
        if bytes[i] == b',' {
            i += 1;
            continue;
        }
        if !is_ident_start(bytes[i]) {
            i = skip_value(body, i)?;
            continue;
        }
        let key_at = i;
        i += 1;
        while i < bytes.len() && is_ident_cont(bytes[i]) {
            i += 1;
        }
        let key = &body[key_at..i];
        i = skip_ws_comments(body, i);
        if i >= bytes.len() || bytes[i] != b':' {
            continue;
        }
        i += 1;
        i = skip_ws_comments(body, i);
        match key {
            "eager" => {
                if body[i..].starts_with("true") {
                    opts.eager = Some(true);
                    i += 4;
                } else if body[i..].starts_with("false") {
                    opts.eager = Some(false);
                    i += 5;
                } else {
                    return Err("import.meta.glob eager must be true or false".into());
                }
            }
            "import" => {
                let (text, n) = parse_string(&body[i..])
                    .map_err(|_| "import.meta.glob import must be a string".to_string())?;
                opts.import_name = Some(text);
                i += n;
            }
            "query" | "as" => {
                let (text, n) = parse_string(&body[i..]).map_err(|_| {
                    "import.meta.glob query must be a string".to_string()
                })?;
                if key == "query" || opts.query.is_empty() {
                    opts.query = normalize_query(&text);
                }
                i += n;
            }
            _ => i = skip_value(body, i)?,
        }
    }
    Ok((opts, end))
}

fn normalize_query(text: &str) -> String {
    let text = text.trim();
    if text.is_empty() {
        String::new()
    } else if text.starts_with('?') {
        text.to_string()
    } else {
        format!("?{text}")
    }
}

fn skip_value(code: &str, i: usize) -> Result<usize, String> {
    let i = skip_ws_comments(code, i);
    let bytes = code.as_bytes();
    if i >= bytes.len() {
        return Ok(i);
    }
    match bytes[i] {
        b'\'' | b'"' | b'`' => end_string(code, i),
        b'{' => skip_balanced(code, i, b'{', b'}'),
        b'[' => skip_balanced(code, i, b'[', b']'),
        _ => {
            let mut j = i;
            while j < bytes.len() && bytes[j] != b',' && bytes[j] != b'}' && bytes[j] != b']' {
                j += 1;
            }
            Ok(j)
        }
    }
}

fn skip_balanced(code: &str, i: usize, open: u8, close: u8) -> Result<usize, String> {
    let bytes = code.as_bytes();
    if i >= bytes.len() || bytes[i] != open {
        return Err("import.meta.glob options must be an object".into());
    }
    let mut depth = 0;
    let mut j = i;
    while j < bytes.len() {
        if bytes[j] == b'\'' || bytes[j] == b'"' || bytes[j] == b'`' {
            j = end_string(code, j)?;
            continue;
        }
        if bytes[j] == b'/' && j + 1 < bytes.len() && (bytes[j + 1] == b'/' || bytes[j + 1] == b'*')
        {
            let next = skip_ws_comments(code, j);
            if next == j {
                j += 1;
            } else {
                j = next;
            }
            continue;
        }
        if bytes[j] == open {
            depth += 1;
        }
        if bytes[j] == close {
            depth -= 1;
            if depth == 0 {
                return Ok(j + 1);
            }
        }
        j += 1;
    }
    Err("import.meta.glob options are not closed".into())
}

fn skip_angles(code: &str, i: usize) -> Result<usize, String> {
    let bytes = code.as_bytes();
    let mut depth = 0;
    let mut j = i;
    while j < bytes.len() {
        if bytes[j] == b'\'' || bytes[j] == b'"' || bytes[j] == b'`' {
            j = end_string(code, j)?;
            continue;
        }
        if bytes[j] == b'<' {
            depth += 1;
        }
        if bytes[j] == b'>' {
            depth -= 1;
            if depth == 0 {
                return Ok(j + 1);
            }
        }
        j += 1;
    }
    Err("import.meta.glob type argument is not closed".into())
}

fn end_string(code: &str, i: usize) -> Result<usize, String> {
    let (_, n) = parse_string(&code[i..])?;
    Ok(i + n)
}

fn parse_string(code: &str) -> Result<(String, usize), String> {
    let mut chars = code.char_indices();
    let Some((_, quote)) = chars.next() else {
        return Err("expected string".into());
    };
    if quote != '"' && quote != '\'' && quote != '`' {
        return Err("expected string".into());
    }
    let mut out = String::new();
    while let Some((off, c)) = chars.next() {
        if c == '\\' {
            let Some((_, n)) = chars.next() else {
                break;
            };
            out.push(match n {
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                other => other,
            });
            continue;
        }
        if c == '$' && quote == '`' && code[off + 1..].starts_with('{') {
            return Err("dynamic".into());
        }
        if c == quote {
            return Ok((out, off + quote.len_utf8()));
        }
        out.push(c);
    }
    Err("unterminated string".into())
}

fn skip_ws_comments(code: &str, mut i: usize) -> usize {
    loop {
        let rest = &code[i..];
        let trimmed = rest.trim_start();
        i += rest.len() - trimmed.len();
        if trimmed.starts_with("//") {
            i += trimmed.find('\n').map(|n| n + 1).unwrap_or(trimmed.len());
            continue;
        }
        if trimmed.starts_with("/*") {
            i += trimmed[2..]
                .find("*/")
                .map(|n| 2 + n + 2)
                .unwrap_or(trimmed.len());
            continue;
        }
        return i;
    }
}

fn prologue_end(code: &str) -> usize {
    let mut i = 0;
    if let Some(rest) = code.strip_prefix("#!") {
        i = 2 + rest.find('\n').map(|n| n + 1).unwrap_or(rest.len());
    }
    loop {
        let j = skip_ws_comments(code, i);
        let rest = &code[j..];
        let quote = rest.as_bytes().first().copied();
        if quote != Some(b'"') && quote != Some(b'\'') {
            return j;
        }
        let Ok((text, n)) = parse_string(rest) else {
            return j;
        };
        if !text.starts_with("use ") {
            return j;
        }
        let mut k = skip_ws_comments(code, j + n);
        if code[k..].starts_with(';') {
            k += 1;
        }
        i = k;
    }
}

fn js_string(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into())
}

fn is_ident(text: &str) -> bool {
    let mut chars = text.chars();
    match chars.next() {
        Some(c) if c == '_' || c.is_ascii_alphabetic() => {}
        _ => return false,
    }
    chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
}

fn is_ident_start(b: u8) -> bool {
    b == b'_' || b.is_ascii_alphabetic()
}

fn is_ident_cont(b: u8) -> bool {
    b == b'_' || b.is_ascii_alphanumeric()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "lacho-glob-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join("src/pages/nested")).unwrap();
        std::fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        std::fs::write(root.join("src/pages/Onboarding.tsx"), "export {}\n").unwrap();
        std::fs::write(root.join("src/pages/NotFound.tsx"), "export {}\n").unwrap();
        std::fs::write(root.join("src/pages/nested/Deep.tsx"), "export {}\n").unwrap();
        std::fs::write(root.join("src/pages/skip.js"), "export {}\n").unwrap();
        std::fs::write(root.join("node_modules/pkg/x.tsx"), "export {}\n").unwrap();
        root
    }

    #[test]
    fn a_glob_becomes_a_map_of_imports() {
        let root = tree();
        let file = root.join("src/main.tsx");
        let out = expand(
            "const pages = import.meta.glob('./pages/*.tsx')\n",
            &file,
            &root,
        )
        .unwrap()
        .unwrap();
        assert!(!out.contains("import.meta.glob"));
        assert!(out.contains("\"./pages/NotFound.tsx\":() => import(\"./pages/NotFound.tsx\")"));
        assert!(out.contains("\"./pages/Onboarding.tsx\":() => import(\"./pages/Onboarding.tsx\")"));
        assert!(!out.contains("Deep"));
        assert!(!out.contains("skip.js"));
        assert!(!out.contains("node_modules"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_double_star_walks_and_skips_dependencies() {
        let root = tree();
        let file = root.join("src/main.tsx");
        let out = expand(
            "const pages = import.meta.glob('./pages/**/*.tsx')\n",
            &file,
            &root,
        )
        .unwrap()
        .unwrap();
        assert!(out.contains("./pages/nested/Deep.tsx"));
        assert!(out.contains("./pages/Onboarding.tsx"));
        assert!(!out.contains("node_modules"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn braces_and_negatives_filter_the_list() {
        let root = tree();
        let file = root.join("src/main.tsx");
        let out = expand(
            "const pages = import.meta.glob(['./pages/*.{tsx,js}', '!./pages/skip.js'])\n",
            &file,
            &root,
        )
        .unwrap()
        .unwrap();
        assert!(out.contains("./pages/Onboarding.tsx"));
        assert!(!out.contains("skip.js"));
        assert!(!out.contains("Deep"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn eager_imports_are_hoisted() {
        let root = tree();
        let file = root.join("src/main.tsx");
        std::fs::write(&file, "").unwrap();
        let out = expand(
            "\"use client\";\nconst pages = import.meta.globEager('./pages/NotFound.tsx')\n",
            &file,
            &root,
        )
        .unwrap()
        .unwrap();
        assert!(out.starts_with("\"use client\";\nimport * as __lacho_glob_0 from \"./pages/NotFound.tsx\";\n"));
        assert!(out.contains("\"./pages/NotFound.tsx\":__lacho_glob_0"));
        assert!(!out.contains("import.meta.glob"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_comment_is_left_alone() {
        let root = tree();
        let file = root.join("src/main.tsx");
        let code = "// import.meta.glob('./pages/*.tsx')\nconst s = \"import.meta.glob('./pages/*.tsx')\"\n";
        assert!(expand(code, &file, &root).unwrap().is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_named_import_reads_that_export() {
        let root = tree();
        let file = root.join("src/main.tsx");
        let out = expand(
            "const pages = import.meta.glob('./pages/NotFound.tsx', { import: 'default' })\n",
            &file,
            &root,
        )
        .unwrap()
        .unwrap();
        assert!(out.contains("import(\"./pages/NotFound.tsx\").then(m => m.default)"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
