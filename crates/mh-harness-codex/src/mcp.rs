//! MCP servers in code mode (codex rust-v0.177.4). Every server's tools are a *deferred* namespace
//! `mcp__<server>`: the `exec` description does not list them; the permissions message gets a
//! `<tools>` fragment naming the namespaces (`core/src/context/world_state/tools.rs`), and inside
//! a cell they are `tools.mcp__<server>__<tool>` with a TypeScript declaration in `ALL_TOOLS`
//! (`tools/src/code_mode.rs`, `code-mode-protocol/src/description.rs`). Input schemas go through
//! codex's normalization (`tools/src/json_schema.rs`: sanitize, prune unreachable definitions,
//! compaction over 5000 bytes) and are rendered by `json_schema_types.rs` (Legacy composition, the
//! default). Results reach the script as the server's `CallToolResult` (`_meta` dropped); a failed
//! call is an `isError` result, not an exception (`core/src/mcp_tool_call.rs`). The three
//! resource tools answer with JSON strings (`core/src/tools/handlers/mcp_resource.rs`).

use mh_core::json::Json;
use mh_mcp::{Mcp, RawError, Servers};
use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

/// One MCP tool as code mode exposes it.
pub struct Tool {
    /// The global name on `tools` (`mcp__docs__search`).
    pub js: String,
    /// `ToolName` Display (namespace + name, no separator): the name in argument errors.
    pub shown: String,
    /// The `ALL_TOOLS` description (with the declaration).
    pub description: String,
    pub server: Arc<Mcp>,
    pub raw: String,
}

/// The MCP tools of a session and the `<tools>` fragment naming their namespaces.
#[derive(Default)]
pub struct Catalog {
    pub tools: Vec<Tool>,
    pub fragment: Option<String>,
}

// ---- naming ----

/// `sanitize_responses_api_tool_name`.
pub fn sanitize_name(name: &str) -> String {
    let s: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' }).collect();
    if s.is_empty() {
        "_".into()
    } else {
        s
    }
}

/// `normalize_code_mode_identifier`.
pub fn identifier(key: &str) -> String {
    let s: String = key.chars().enumerate().map(|(i, c)| if c == '_' || c == '$' || (if i == 0 { c.is_ascii_alphabetic() } else { c.is_ascii_alphanumeric() }) { c } else { '_' }).collect();
    if s.is_empty() {
        "_".into()
    } else {
        s
    }
}

/// `code_mode_name_for_tool_name`.
fn code_mode_name(ns: &str, name: &str) -> String {
    if ns.ends_with('_') || name.starts_with('_') {
        format!("{ns}{name}")
    } else {
        format!("{ns}__{name}")
    }
}

// ---- small JSON helpers (objects are ordered key lists) ----

fn obj_mut(v: &mut Json) -> Option<&mut Vec<(String, Json)>> {
    match v {
        Json::Obj(m) => Some(m),
        _ => None,
    }
}

fn has(m: &[(String, Json)], k: &str) -> bool {
    m.iter().any(|(x, _)| x == k)
}

fn get_mut<'a>(m: &'a mut [(String, Json)], k: &str) -> Option<&'a mut Json> {
    m.iter_mut().find(|(x, _)| x == k).map(|(_, v)| v)
}

fn remove(m: &mut Vec<(String, Json)>, k: &str) -> Option<Json> {
    let i = m.iter().position(|(x, _)| x == k)?;
    Some(m.remove(i).1)
}

/// `Map::insert`: replace in place, or append.
fn insert(m: &mut Vec<(String, Json)>, k: &str, v: Json) {
    match get_mut(m, k) {
        Some(x) => *x = v,
        None => m.push((k.to_string(), v)),
    }
}

/// RFC 6901 pointer lookup (`Value::pointer`).
fn pointer<'a>(root: &'a Json, p: &str) -> Option<&'a Json> {
    if p.is_empty() {
        return Some(root);
    }
    let rest = p.strip_prefix('/')?;
    let mut cur = root;
    for tok in rest.split('/') {
        let t = tok.replace("~1", "/").replace("~0", "~");
        cur = match cur {
            Json::Obj(m) => m.iter().find(|(k, _)| *k == t).map(|(_, v)| v)?,
            Json::Arr(a) => {
                if t.is_empty() || (t.len() > 1 && t.starts_with('0')) || !t.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                a.get(t.parse::<usize>().ok()?)?
            }
            _ => return None,
        };
    }
    Some(cur)
}

fn percent_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let h = (*b.get(i + 1)? as char).to_digit(16)?;
            let l = (*b.get(i + 2)? as char).to_digit(16)?;
            out.push((h * 16 + l) as u8);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

// ---- input schema normalization (tools/src/json_schema.rs) ----

const DEFINITION_TABLES: [&str; 2] = ["$defs", "definitions"];
const SCHEMA_CHILDREN: [&str; 4] = ["items", "anyOf", "oneOf", "allOf"];
const COMPOSITIONS: [&str; 3] = ["anyOf", "oneOf", "allOf"];
const TYPES: [&str; 7] = ["string", "number", "boolean", "integer", "object", "array", "null"];
/// `DEFAULT_COMPACT_TOOL_SCHEMA_BYTES`.
const COMPACT_SCHEMA_BYTES: usize = 5_000;
const MAX_COMPACT_DEPTH: usize = 3;

fn schema_types(m: &[(String, Json)]) -> Vec<&'static str> {
    let known = |s: &str| TYPES.iter().find(|t| **t == s).copied();
    match m.iter().find(|(k, _)| k == "type").map(|(_, v)| v) {
        Some(Json::Str(s)) => known(s).into_iter().collect(),
        Some(Json::Arr(a)) => a.iter().filter_map(|t| t.as_str()).filter_map(known).collect(),
        _ => Vec::new(),
    }
}

/// `sanitize_json_schema`.
fn sanitize(v: &mut Json) {
    match v {
        Json::Bool(_) => *v = Json::obj().with("type", "string"),
        Json::Arr(a) => a.iter_mut().for_each(sanitize),
        Json::Obj(m) => {
            for key in ["properties", "$defs", "definitions"] {
                match get_mut(m, key) {
                    None => {}
                    Some(Json::Obj(t)) => t.iter_mut().for_each(|(_, x)| sanitize(x)),
                    Some(_) => {
                        if key != "properties" {
                            remove(m, key);
                        }
                    }
                }
            }
            for key in SCHEMA_CHILDREN.into_iter().chain(["prefixItems", "additionalProperties"]) {
                if let Some(x) = get_mut(m, key) {
                    if !(key == "additionalProperties" && matches!(x, Json::Bool(_))) {
                        sanitize(x);
                    }
                }
            }
            if let Some(c) = remove(m, "const") {
                insert(m, "enum", Json::Arr(vec![c]));
            }
            let mut types = schema_types(m);
            if types.is_empty() && (has(m, "$ref") || COMPOSITIONS.iter().any(|k| has(m, k))) {
                return;
            }
            if types.is_empty() {
                let t = if has(m, "properties") || has(m, "required") || has(m, "additionalProperties") {
                    "object"
                } else if has(m, "items") || has(m, "prefixItems") {
                    "array"
                } else if has(m, "enum") || has(m, "format") {
                    "string"
                } else if ["minimum", "maximum", "exclusiveMinimum", "exclusiveMaximum", "multipleOf"].iter().any(|k| has(m, k)) {
                    "number"
                } else {
                    m.retain(|(k, v)| k == "encrypted" && v.as_bool() == Some(true));
                    return;
                };
                types.push(t);
            }
            match types.as_slice() {
                [t] => insert(m, "type", Json::from(*t)),
                ts => insert(m, "type", Json::Arr(ts.iter().map(|t| Json::from(*t)).collect())),
            }
            if types.contains(&"object") && !has(m, "properties") {
                insert(m, "properties", Json::obj());
            }
            if types.contains(&"array") && !has(m, "items") {
                insert(m, "items", Json::obj().with("type", "string"));
            }
        }
        _ => {}
    }
}

/// `parse_local_definition_ref`: (table, name) of `#/$defs/<name>/…`.
fn local_definition(r: &str) -> Option<(&'static str, String)> {
    let p = percent_decode(r.strip_prefix('#')?)?;
    let rest = p.strip_prefix('/')?;
    let mut toks = rest.split('/').map(|t| t.replace("~1", "/").replace("~0", "~"));
    let table = toks.next()?;
    let table = DEFINITION_TABLES.into_iter().find(|t| *t == table)?;
    Some((table, toks.next()?))
}

/// `for_each_schema_child`: properties' values, items/anyOf/oneOf/allOf, a schema
/// additionalProperties, and (with `defs`) the definition tables' values.
fn children(m: &[(String, Json)], defs: bool) -> Vec<&Json> {
    let mut out = Vec::new();
    if let Some((_, Json::Obj(p))) = m.iter().find(|(k, _)| k == "properties") {
        out.extend(p.iter().map(|(_, v)| v));
    }
    for k in SCHEMA_CHILDREN {
        if let Some((_, v)) = m.iter().find(|(x, _)| x == k) {
            out.push(v);
        }
    }
    if let Some((_, v)) = m.iter().find(|(k, _)| k == "additionalProperties") {
        if !matches!(v, Json::Bool(_)) {
            out.push(v);
        }
    }
    if defs {
        for t in DEFINITION_TABLES {
            if let Some((_, Json::Obj(d))) = m.iter().find(|(k, _)| k == t) {
                out.extend(d.iter().map(|(_, v)| v));
            }
        }
    }
    out
}

/// `for_each_schema_child_mut`.
fn children_mut(m: &mut [(String, Json)], defs: bool, f: &mut dyn FnMut(&mut Json)) {
    for (k, v) in m.iter_mut() {
        let k = k.as_str();
        if k == "properties" {
            if let Json::Obj(p) = v {
                p.iter_mut().for_each(|(_, x)| f(x));
            }
        }
    }
    for key in SCHEMA_CHILDREN {
        if let Some(v) = get_mut(m, key) {
            f(v);
        }
    }
    if let Some(v) = get_mut(m, "additionalProperties") {
        if !matches!(v, Json::Bool(_)) {
            f(v);
        }
    }
    if defs {
        for t in DEFINITION_TABLES {
            if let Some(Json::Obj(d)) = get_mut(m, t) {
                d.iter_mut().for_each(|(_, x)| f(x));
            }
        }
    }
}

fn ref_of(m: &[(String, Json)]) -> Option<(&'static str, String)> {
    m.iter().find(|(k, _)| k == "$ref").and_then(|(_, v)| v.as_str()).and_then(local_definition)
}

fn refs_outside_definitions(v: &Json, out: &mut Vec<(&'static str, String)>) {
    match v {
        Json::Arr(a) => a.iter().for_each(|x| refs_outside_definitions(x, out)),
        Json::Obj(m) => {
            out.extend(ref_of(m));
            for c in children(m, false) {
                refs_outside_definitions(c, out);
            }
        }
        _ => {}
    }
}

fn all_refs(v: &Json, out: &mut Vec<(&'static str, String)>) {
    match v {
        Json::Arr(a) => a.iter().for_each(|x| all_refs(x, out)),
        Json::Obj(m) => {
            out.extend(ref_of(m));
            m.iter().for_each(|(_, x)| all_refs(x, out));
        }
        _ => {}
    }
}

/// `prune_unreachable_definitions`.
fn prune_definitions(v: &mut Json) {
    let mut pending = Vec::new();
    refs_outside_definitions(v, &mut pending);
    let mut reachable: Vec<(&'static str, String)> = Vec::new();
    while let Some(p) = pending.pop() {
        if reachable.contains(&p) {
            continue;
        }
        if let Some(d) = v.get(p.0).and_then(|t| t.get(&p.1)) {
            all_refs(d, &mut pending);
        }
        reachable.push(p);
    }
    let Some(m) = obj_mut(v) else { return };
    for t in DEFINITION_TABLES {
        if let Some(Json::Obj(d)) = get_mut(m, t) {
            d.retain(|(n, _)| reachable.iter().any(|(rt, rn)| *rt == t && rn == n));
            if d.is_empty() {
                remove(m, t);
            }
        }
    }
}

/// The value as codex's `JsonSchema` struct deserializes and serializes it: only its fields, in
/// its field order, maps sorted; `null` fields absent. Err when serde would reject it.
fn to_schema(v: &Json) -> Result<Json, String> {
    let Json::Obj(m) = v else { return Err("invalid type: expected struct JsonSchema".into()) };
    let field = |k: &str| m.iter().find(|(x, _)| x == k).map(|(_, v)| v).filter(|v| !matches!(v, Json::Null));
    let map = |k: &str| -> Result<Option<Json>, String> {
        match field(k) {
            None => Ok(None),
            Some(Json::Obj(t)) => {
                let mut s: BTreeMap<&str, Json> = BTreeMap::new();
                for (n, x) in t {
                    s.insert(n, to_schema(x)?);
                }
                Ok(Some(Json::Obj(s.into_iter().map(|(n, x)| (n.to_string(), x)).collect())))
            }
            Some(_) => Err(format!("invalid type for `{k}`")),
        }
    };
    let list = |k: &str| -> Result<Option<Json>, String> {
        match field(k) {
            None => Ok(None),
            Some(Json::Arr(a)) => Ok(Some(Json::Arr(a.iter().map(to_schema).collect::<Result<_, _>>()?))),
            Some(_) => Err(format!("invalid type for `{k}`")),
        }
    };
    let mut o = Json::obj();
    if let Some(r) = field("$ref") {
        o = o.with("$ref", Json::Str(r.as_str().ok_or("invalid type for `$ref`")?.into()));
    }
    if let Some(t) = field("type") {
        let ok = |x: &Json| x.as_str().is_some_and(|s| TYPES.contains(&s));
        match t {
            Json::Arr(a) if a.iter().all(ok) => {}
            x if ok(x) => {}
            _ => return Err("unknown schema type".into()),
        }
        o = o.with("type", t.clone());
    }
    if let Some(d) = field("description") {
        o = o.with("description", Json::Str(d.as_str().ok_or("invalid type for `description`")?.into()));
    }
    if let Some(e) = field("encrypted") {
        o = o.with("encrypted", Json::Bool(e.as_bool().ok_or("invalid type for `encrypted`")?));
    }
    if let Some(e) = field("enum") {
        if !matches!(e, Json::Arr(_)) {
            return Err("invalid type for `enum`".into());
        }
        o = o.with("enum", e.clone());
    }
    if let Some(i) = field("items") {
        o = o.with("items", to_schema(i)?);
    }
    if let Some(n) = field("minItems") {
        match n.as_f64() {
            Some(f) if f >= 0.0 && f.fract() == 0.0 => o = o.with("minItems", n.clone()),
            _ => return Err("invalid type for `minItems`".into()),
        }
    }
    if let Some(p) = map("properties")? {
        o = o.with("properties", p);
    }
    if let Some(r) = field("required") {
        match r {
            Json::Arr(a) if a.iter().all(|x| x.as_str().is_some()) => o = o.with("required", r.clone()),
            _ => return Err("invalid type for `required`".into()),
        }
    }
    if let Some(a) = field("additionalProperties") {
        o = o.with("additionalProperties", if let Json::Bool(b) = a { Json::Bool(*b) } else { to_schema(a)? });
    }
    for k in COMPOSITIONS {
        if let Some(l) = list(k)? {
            o = o.with(k, l);
        }
    }
    for k in DEFINITION_TABLES {
        if let Some(d) = map(k)? {
            o = o.with(k, d);
        }
    }
    Ok(o)
}

fn strip_descriptions(v: &mut Json) {
    match v {
        Json::Arr(a) => a.iter_mut().for_each(strip_descriptions),
        Json::Obj(m) => {
            remove(m, "description");
            children_mut(m, true, &mut strip_descriptions);
        }
        _ => {}
    }
}

fn refs_to_empty(v: &mut Json) {
    match v {
        Json::Arr(a) => a.iter_mut().for_each(refs_to_empty),
        Json::Obj(m) => {
            if ref_of(m).is_some() {
                *v = Json::obj();
                return;
            }
            children_mut(m, false, &mut refs_to_empty);
        }
        _ => {}
    }
}

fn drop_definitions(v: &mut Json) {
    refs_to_empty(v);
    if let Some(m) = obj_mut(v) {
        for t in DEFINITION_TABLES {
            remove(m, t);
        }
    }
}

fn collapse_deep(v: &mut Json, depth: usize) {
    match v {
        Json::Arr(a) => a.iter_mut().for_each(|x| collapse_deep(x, depth)),
        Json::Obj(m) => {
            let complex = SCHEMA_CHILDREN.iter().any(|k| has(m, k)) || has(m, "properties") || has(m, "additionalProperties") || has(m, "$ref");
            if depth >= MAX_COMPACT_DEPTH && complex {
                *v = Json::obj();
                return;
            }
            children_mut(m, false, &mut |x| collapse_deep(x, depth + 1));
        }
        _ => {}
    }
}

fn prune_compositions(v: &mut Json) {
    match v {
        Json::Arr(a) => a.iter_mut().for_each(prune_compositions),
        Json::Obj(m) => {
            if COMPOSITIONS.iter().any(|k| has(m, k)) {
                *v = Json::obj();
                return;
            }
            children_mut(m, false, &mut prune_compositions);
        }
        _ => {}
    }
}

/// `parse_mcp_tool` + `parse_external_tool_input_schema`: the input schema as code mode renders
/// it. Err when codex would drop the tool.
pub fn input_schema(raw: &Json) -> Result<Json, String> {
    let mut v = match raw {
        Json::Obj(_) => raw.clone(),
        _ => Json::obj(),
    };
    if let Some(m) = obj_mut(&mut v) {
        if m.iter().find(|(k, _)| k == "properties").is_none_or(|(_, p)| matches!(p, Json::Null)) {
            insert(m, "properties", Json::obj());
        }
    }
    sanitize(&mut v);
    prune_definitions(&mut v);
    let passes: [fn(&mut Json); 4] = [strip_descriptions, drop_definitions, |v| collapse_deep(v, 0), prune_compositions];
    let mut schema = None;
    for pass in passes {
        let s = to_schema(&v)?;
        if s.to_string().len() > COMPACT_SCHEMA_BYTES {
            pass(&mut v);
        } else {
            schema = Some(s);
            break;
        }
    }
    let schema = match schema {
        Some(s) => s,
        None => to_schema(&v)?,
    };
    if schema.str("type") == Some("null") {
        return Err("tool input schema must not be a singleton null type".into());
    }
    Ok(schema)
}

// ---- TypeScript rendering (code-mode-protocol/src/json_schema_types.rs, Legacy) ----

/// `DEFAULT_INPUT_SCHEMA_MAX_BYTES`.
const RENDER_MAX_BYTES: usize = 16_000;
const MAX_REF_EXPANSIONS_PER_PATH: usize = 2;
const MAX_TOTAL_REF_EXPANSIONS: usize = 32;
const RENDER_WORK_MULTIPLIER: usize = 4;

#[derive(PartialEq, Debug)]
enum Ty {
    Atom(String),
    Union(Vec<Ty>),
}

impl Ty {
    fn atom(s: impl Into<String>) -> Ty {
        Ty::Atom(s.into())
    }
    fn unknown() -> Ty {
        Ty::atom("unknown")
    }
    fn is_unknown(&self) -> bool {
        matches!(self, Ty::Atom(s) if s == "unknown")
    }
    fn union(mut v: Vec<Ty>) -> Ty {
        if v.len() == 1 {
            v.remove(0)
        } else {
            Ty::Union(v)
        }
    }
    fn len(&self) -> usize {
        self.to_string().len()
    }
}

impl std::fmt::Display for Ty {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Ty::Atom(s) => f.write_str(s),
            Ty::Union(v) => {
                for (i, t) in v.iter().enumerate() {
                    if i > 0 {
                        f.write_str(" | ")?;
                    }
                    write!(f, "{t}")?;
                }
                Ok(())
            }
        }
    }
}

struct Renderer<'a> {
    root: &'a Json,
    nested_resource_depth: usize,
    active: BTreeMap<String, usize>,
    remaining_refs: usize,
    work: usize,
    exhausted: bool,
}

fn literal(v: &Json) -> String {
    v.to_string()
}

fn literal_bound(v: &Json) -> usize {
    match v {
        Json::Null => 4,
        Json::Bool(false) => 5,
        Json::Bool(true) => 4,
        Json::Num(_) => v.to_string().len(),
        Json::Str(s) => s.len().saturating_mul(6).saturating_add(2),
        Json::Arr(a) => a.iter().fold(2usize, |n, x| n.saturating_add(1).saturating_add(literal_bound(x))),
        Json::Obj(m) => m.iter().fold(2usize, |n, (k, x)| n.saturating_add(4).saturating_add(k.len().saturating_mul(6)).saturating_add(literal_bound(x))),
    }
}

fn property_name(n: &str) -> String {
    if identifier(n) == n {
        n.to_string()
    } else {
        Json::Str(n.into()).to_string()
    }
}

impl<'a> Renderer<'a> {
    fn new(root: &'a Json, max: usize) -> Renderer<'a> {
        Renderer { root, nested_resource_depth: 0, active: BTreeMap::new(), remaining_refs: MAX_TOTAL_REF_EXPANSIONS, work: max.saturating_mul(RENDER_WORK_MULTIPLIER), exhausted: false }
    }

    fn consume(&mut self, n: usize) -> bool {
        if n > self.work {
            self.exhausted = true;
            false
        } else {
            self.work -= n;
            true
        }
    }

    fn finish(&mut self, t: Ty) -> Ty {
        if self.consume(t.len()) {
            t
        } else {
            Ty::unknown()
        }
    }

    fn line(&mut self, lines: &mut Vec<String>, l: String) -> bool {
        if !self.consume(l.len()) {
            return false;
        }
        lines.push(l);
        true
    }

    fn lit(&mut self, v: &Json) -> String {
        if literal_bound(v) > self.work {
            self.exhausted = true;
            "unknown".into()
        } else {
            literal(v)
        }
    }

    fn render(&mut self, s: &Json) -> Ty {
        if self.exhausted {
            return Ty::unknown();
        }
        let nested = !std::ptr::eq(s, self.root) && matches!(s, Json::Obj(m) if has(m, "$id"));
        if nested {
            self.nested_resource_depth += 1;
        }
        let t = match s {
            Json::Bool(true) => Ty::unknown(),
            Json::Bool(false) => Ty::atom("never"),
            Json::Obj(m) => self.render_map(m),
            _ => Ty::unknown(),
        };
        if nested {
            self.nested_resource_depth -= 1;
        }
        self.finish(t)
    }

    fn render_map(&mut self, m: &[(String, Json)]) -> Ty {
        if self.exhausted {
            return Ty::unknown();
        }
        let field = |k: &str| m.iter().find(|(x, _)| x == k).map(|(_, v)| v);
        if has(m, "$ref") {
            return self.render_ref(m);
        }
        if let Some(c) = field("const") {
            return Ty::atom(self.lit(c));
        }
        if let Some(Json::Arr(vals)) = field("enum") {
            let mut out = Vec::new();
            for v in vals {
                let l = self.lit(v);
                if self.exhausted || !self.consume(l.len()) {
                    return Ty::unknown();
                }
                out.push(Ty::atom(l));
            }
            if !out.is_empty() {
                return Ty::union(out);
            }
        }
        for key in COMPOSITIONS {
            let Some(Json::Arr(variants)) = field(key) else { continue };
            if variants.is_empty() {
                continue;
            }
            let mut parts = Vec::new();
            for v in variants {
                if self.exhausted {
                    return Ty::unknown();
                }
                parts.push(self.render(v));
            }
            return if key == "allOf" {
                Ty::atom(parts.iter().map(|p| p.to_string()).map(|s| if s.contains(" | ") { format!("({s})") } else { s }).collect::<Vec<_>>().join(" & "))
            } else {
                Ty::union(parts)
            };
        }
        self.render_base(m)
    }

    fn render_base(&mut self, m: &[(String, Json)]) -> Ty {
        match m.iter().find(|(k, _)| k == "type").map(|(_, v)| v) {
            Some(Json::Arr(ts)) => {
                let mut out = Vec::new();
                for t in ts.iter().filter_map(|t| t.as_str()) {
                    if self.exhausted {
                        return Ty::unknown();
                    }
                    out.push(self.render_type(m, t));
                }
                if !out.is_empty() {
                    return Ty::union(out);
                }
            }
            Some(Json::Str(t)) => return self.render_type(m, t),
            _ => {}
        }
        if ["properties", "additionalProperties", "required"].iter().any(|k| has(m, k)) {
            return self.render_object(m);
        }
        if has(m, "items") || has(m, "prefixItems") {
            return self.render_array(m);
        }
        Ty::unknown()
    }

    fn render_ref(&mut self, m: &[(String, Json)]) -> Ty {
        let mut referenced = Ty::unknown();
        if self.nested_resource_depth == 0 {
            let ptr = m.iter().find(|(k, _)| k == "$ref").and_then(|(_, v)| v.as_str()).and_then(|r| r.strip_prefix('#')).and_then(percent_decode).filter(|p| p.is_empty() || p.starts_with('/'));
            if let Some(p) = ptr {
                let active = self.active.get(&p).copied().unwrap_or(0);
                if active < MAX_REF_EXPANSIONS_PER_PATH && self.remaining_refs > 0 {
                    let root = self.root;
                    if let Some(target) = pointer(root, &p) {
                        self.remaining_refs -= 1;
                        self.active.insert(p.clone(), active + 1);
                        referenced = self.render(target);
                        if active == 0 {
                            self.active.remove(&p);
                        } else {
                            self.active.insert(p, active);
                        }
                    }
                }
            }
        }
        if self.exhausted {
            return Ty::unknown();
        }
        let siblings: Vec<(String, Json)> = m.iter().filter(|(k, _)| !matches!(k.as_str(), "$ref" | "$defs" | "definitions")).cloned().collect();
        let renderable = ["const", "enum", "anyOf", "oneOf", "allOf", "type", "properties", "additionalProperties", "required", "items", "prefixItems"];
        if !renderable.iter().any(|k| has(&siblings, k)) {
            return referenced;
        }
        let sib = self.render_map(&siblings);
        if referenced.is_unknown() {
            sib
        } else if sib.is_unknown() {
            referenced
        } else {
            Ty::atom(format!("({referenced}) & ({sib})"))
        }
    }

    fn render_type(&mut self, m: &[(String, Json)], t: &str) -> Ty {
        match t {
            "string" => Ty::atom("string"),
            "number" | "integer" => Ty::atom("number"),
            "boolean" => Ty::atom("boolean"),
            "null" => Ty::atom("null"),
            "array" => self.render_array(m),
            "object" => self.render_object(m),
            _ => Ty::unknown(),
        }
    }

    fn render_array(&mut self, m: &[(String, Json)]) -> Ty {
        let field = |k: &str| m.iter().find(|(x, _)| x == k).map(|(_, v)| v);
        if let Some(items) = field("items") {
            let t = self.render(items);
            if self.exhausted {
                return Ty::unknown();
            }
            return Ty::atom(format!("Array<{t}>"));
        }
        if let Some(Json::Arr(items)) = field("prefixItems") {
            let mut ts = Vec::new();
            for it in items {
                if self.exhausted {
                    return Ty::unknown();
                }
                ts.push(self.render(it).to_string());
            }
            if !ts.is_empty() {
                return Ty::atom(format!("[{}]", ts.join(", ")));
            }
        }
        Ty::atom("unknown[]")
    }

    fn additional_line(&mut self, lines: &mut Vec<String>, m: &[(String, Json)], no_props: bool, prefix: &str) -> bool {
        match m.iter().find(|(k, _)| k == "additionalProperties").map(|(_, v)| v) {
            Some(Json::Bool(false)) => true,
            Some(Json::Bool(true)) => self.line(lines, format!("{prefix}[key: string]: unknown;")),
            Some(v) => {
                let t = self.render(v);
                self.line(lines, format!("{prefix}[key: string]: {t};"))
            }
            None if no_props => self.line(lines, format!("{prefix}[key: string]: unknown;")),
            None => true,
        }
    }

    fn property(&mut self, name: &str, v: &Json, required: &[&str]) -> String {
        if name.len() > self.work {
            self.exhausted = true;
            return "unknown".into();
        }
        let opt = if required.contains(&name) { "" } else { "?" };
        let n = property_name(name);
        let t = self.render(v);
        if self.exhausted {
            return "unknown".into();
        }
        format!("{n}{opt}: {t};")
    }

    fn render_object(&mut self, m: &[(String, Json)]) -> Ty {
        let field = |k: &str| m.iter().find(|(x, _)| x == k).map(|(_, v)| v);
        let required: Vec<&str> = field("required").and_then(|r| r.as_arr()).map(|a| a.iter().filter_map(|x| x.as_str()).collect()).unwrap_or_default();
        let empty = Vec::new();
        let props: &Vec<(String, Json)> = match field("properties") {
            Some(Json::Obj(p)) => p,
            _ => &empty,
        };
        let mut sorted: BTreeMap<&str, &Json> = BTreeMap::new();
        for (k, v) in props {
            sorted.entry(k.as_str()).or_insert(v);
        }
        let described = |v: &Json| v.str("description").is_some_and(|d| !d.is_empty());
        let mut lines = Vec::new();
        if sorted.values().any(|v| described(v)) {
            if !self.line(&mut lines, "{".into()) {
                return Ty::unknown();
            }
            for (name, v) in sorted {
                if let Some(d) = v.str("description") {
                    for l in d.lines().map(str::trim).filter(|l| !l.is_empty()) {
                        if l.len().saturating_add(5) > self.work || !self.line(&mut lines, format!("  // {l}")) {
                            return Ty::unknown();
                        }
                    }
                }
                let p = self.property(name, v, &required);
                if self.exhausted || !self.line(&mut lines, format!("  {p}")) {
                    return Ty::unknown();
                }
            }
            if !self.additional_line(&mut lines, m, props.is_empty(), "  ") || !self.line(&mut lines, "}".into()) {
                return Ty::unknown();
            }
            return Ty::atom(lines.join("\n"));
        }
        for (name, v) in sorted {
            let p = self.property(name, v, &required);
            if self.exhausted || !self.line(&mut lines, p) {
                return Ty::unknown();
            }
        }
        if !self.additional_line(&mut lines, m, props.is_empty(), "") {
            return Ty::unknown();
        }
        if lines.is_empty() {
            return Ty::atom("{}");
        }
        Ty::atom(format!("{{ {} }}", lines.join(" ")))
    }
}

/// `render_json_schema_to_typescript_with_budget` (Legacy composition).
pub fn render_ts(schema: &Json, max: usize) -> String {
    let t = Renderer::new(schema, max).render(schema);
    if t.len() > max {
        "unknown".into()
    } else {
        t.to_string()
    }
}

/// `render_code_mode_signature` for an MCP tool: input `args`, output `CallToolResult<…>` from
/// the listed `outputSchema` (as listed, not normalized).
pub fn signature(js: &str, input: &Json, output: Option<&Json>) -> String {
    let args = render_ts(input, RENDER_MAX_BYTES);
    let empty = Json::obj();
    let sc = render_ts(output.unwrap_or(&empty), RENDER_MAX_BYTES);
    let out = if sc == "unknown" { "CallToolResult".to_string() } else { format!("CallToolResult<{sc}>") };
    format!("{}(args: {args}): Promise<{out}>;", identifier(js))
}

// ---- the session catalog ----

/// `ToolsState::new`: the first line of the namespace description, trimmed, at most 250
/// characters (247 + `...` when longer).
fn namespace_line(d: &str) -> String {
    const MAX: usize = 250;
    let first = d.lines().next().unwrap_or("").trim();
    if first.chars().count() <= MAX {
        return first.to_string();
    }
    let mut s: String = first.chars().take(MAX - 3).collect();
    s.push_str("...");
    s
}

/// `render_namespace_groups` for the first render of one group (`Deferred tool namespaces`) with
/// the 4 KiB budget, rows cut by `truncate_namespace_rows`.
pub fn tools_fragment(namespaces: &BTreeMap<String, String>) -> Option<String> {
    const OPEN: &str = "<tools>";
    const CLOSE: &str = "</tools>";
    const LABEL: &str = "Deferred tool namespaces";
    if namespaces.is_empty() {
        return None;
    }
    let fixed = OPEN.len() + CLOSE.len() + 1 + LABEL.len() + 2;
    let budget = 4096usize.saturating_sub(fixed);
    let rows: Vec<(&str, &str)> = namespaces.iter().map(|(n, d)| (n.as_str(), d.as_str())).collect();
    let names: usize = rows.iter().map(|(n, _)| n.len() + 3).sum();
    let kept: Vec<Option<usize>> = if names > budget {
        let mut left = budget.saturating_sub(64);
        rows.iter()
            .map(|(n, _)| {
                let b = n.len() + 3;
                if b <= left {
                    left -= b;
                    Some(0)
                } else {
                    None
                }
            })
            .collect()
    } else {
        let mut left = budget - names;
        let descs: usize = rows.iter().filter(|(_, d)| !d.is_empty()).map(|(_, d)| d.len() + 2).sum();
        if descs <= left {
            rows.iter().map(|(_, d)| Some(d.len())).collect()
        } else {
            let mut kept = vec![Some(0usize); rows.len()];
            if left > 0 {
                let mut q: std::collections::VecDeque<(usize, std::str::CharIndices)> = rows.iter().enumerate().filter(|(_, (_, d))| !d.is_empty()).map(|(i, (_, d))| (i, d.char_indices())).collect();
                while let Some((i, mut cs)) = q.pop_front() {
                    let Some((at, c)) = cs.next() else { continue };
                    let extra = c.len_utf8() + if at == 0 { 2 } else { 0 };
                    if extra <= left {
                        left -= extra;
                        kept[i] = Some(at + c.len_utf8());
                        q.push_back((i, cs));
                    }
                }
            }
            kept
        }
    };
    let mut body = format!("\n{LABEL}:\n");
    let mut omitted = 0;
    for ((n, d), k) in rows.iter().zip(kept) {
        let Some(bytes) = k else {
            omitted += 1;
            continue;
        };
        if bytes == 0 {
            body.push_str(&format!("- {n}\n"));
        } else if bytes == d.len() {
            body.push_str(&format!("- {n}: {d}\n"));
        } else if let Some(p) = bytes.checked_sub(3) {
            let mut p = p;
            while !d.is_char_boundary(p) {
                p -= 1;
            }
            body.push_str(&format!("- {n}: {}...\n", &d[..p]));
        } else {
            body.push_str(&format!("- {n}\n"));
        }
    }
    if omitted > 0 {
        body.push_str(&format!("... {omitted} additional namespaces omitted.\n"));
    }
    Some(format!("{OPEN}{body}{CLOSE}"))
}

/// The session's MCP tools (servers in name order, tools in listed order; duplicates of a
/// global name keep the first) and the `<tools>` fragment.
pub fn catalog(servers: &Servers) -> Catalog {
    let mut tools: Vec<Tool> = Vec::new();
    let mut namespaces: BTreeMap<String, String> = BTreeMap::new();
    for s in &servers.list {
        let ns = format!("mcp__{}", sanitize_name(&s.name));
        let instructions = s.server_instructions().trim();
        for t in &s.tools {
            let Some((desc, schema)) = s.tool_def(&t.raw) else { continue };
            let input = match input_schema(schema) {
                Ok(i) => i,
                Err(e) => {
                    eprintln!("minimal-harness-codex: mcp({}): skipping tool {}: {}", s.name, t.raw, e);
                    continue;
                }
            };
            let name = sanitize_name(&t.raw);
            let js = identifier(&code_mode_name(&ns, &name));
            if tools.iter().any(|x| x.js == js) {
                eprintln!("minimal-harness-codex: mcp({}): skipping tool {}: its name {} is taken", s.name, t.raw, js);
                continue;
            }
            let mut d = desc.to_string();
            if !instructions.is_empty() {
                d = format!("{d}\n\n{instructions}");
            }
            let sig = signature(&code_mode_name(&ns, &name), &input, t.output_schema.as_ref());
            let description = format!("{d}\n\nexec tool declaration:\n```ts\ndeclare const tools: {{ {sig} }};\n```");
            namespaces.insert(ns.clone(), namespace_line(s.server_instructions()));
            tools.push(Tool { shown: format!("{ns}{name}"), js, description, server: s.clone(), raw: t.raw.clone() });
        }
    }
    Catalog { tools, fragment: tools_fragment(&namespaces) }
}

// ---- calls ----

/// `v` with only `keys`, in that order.
fn pick(v: &Json, keys: &[&str]) -> Json {
    let mut o = Json::obj();
    for k in keys {
        if let Some(x) = v.get(k).filter(|x| !matches!(x, Json::Null)) {
            o = o.with(k, x.clone());
        }
    }
    o
}

const RESOURCE: &[&str] = &["uri", "name", "title", "description", "mimeType", "size", "icons", "_meta", "annotations"];
const TEMPLATE: &[&str] = &["uriTemplate", "name", "title", "description", "mimeType", "icons", "_meta", "annotations"];

/// rmcp's `Content` serialization: the fields of its kind in struct order.
fn content_block(b: &Json) -> Json {
    match b.str("type") {
        Some("text") => pick(b, &["type", "text", "_meta", "annotations"]),
        Some("image") | Some("audio") => pick(b, &["type", "data", "mimeType", "_meta", "annotations"]),
        Some("resource") => {
            let r = b.get("resource").map(|r| if r.get("blob").is_some() { pick(r, &["uri", "mimeType", "blob", "_meta"]) } else { pick(r, &["uri", "mimeType", "text", "_meta"]) });
            let mut o = Json::obj().with("type", "resource");
            if let Some(r) = r {
                o = o.with("resource", r);
            }
            for k in ["_meta", "annotations"] {
                if let Some(x) = b.get(k).filter(|x| !matches!(x, Json::Null)) {
                    o = o.with(k, x.clone());
                }
            }
            o
        }
        Some("resource_link") => {
            let mut o = Json::obj().with("type", "resource_link");
            if let Json::Obj(m) = pick(b, RESOURCE) {
                for (k, v) in m {
                    o = o.with(&k, v);
                }
            }
            o
        }
        _ => b.clone(),
    }
}

/// `code_mode_result` of a `CallToolResult`: content, structuredContent, isError (`_meta` dropped).
pub fn call_result(r: &Json) -> Json {
    let content = r.get("content").and_then(|c| c.as_arr()).map(|a| a.iter().map(content_block).collect()).unwrap_or_default();
    let mut o = Json::obj().with("content", Json::Arr(content));
    if let Some(s) = r.get("structuredContent").filter(|s| !matches!(s, Json::Null)) {
        o = o.with("structuredContent", s.clone());
    }
    if let Some(e) = r.get("isError").and_then(|e| e.as_bool()) {
        o = o.with("isError", e);
    }
    o
}

/// A failed call as the script sees it: an error result with codex's message.
fn call_error(server: &str, raw: &str, e: &str) -> Json {
    let text = format!("tool call error: tool call failed for `{server}/{raw}`\n\nCaused by:\n    {e}");
    Json::obj().with("content", Json::Arr(vec![Json::obj().with("type", "text").with("text", text)])).with("isError", true)
}

/// `tools.<mcp tool>(payload)`.
pub fn call(t: &Tool, payload: &str, abort: &AtomicBool) -> Result<Json, String> {
    let args = Json::parse(payload).map_err(|e| format!("failed to parse function arguments: {e}"))?;
    if !args.is_obj() {
        return Err(format!("tool `{}` expects a JSON object for arguments", t.shown));
    }
    let params = Json::obj().with("name", t.raw.as_str()).with("arguments", args);
    match t.server.request_raw("tools/call", params, abort) {
        Ok(r) => Ok(call_result(&r)),
        Err(e) if e.text() == mh_core::msg::ABORTED => Err(e.text().to_string()),
        Err(e) => Ok(call_error(&t.server.name, &t.raw, e.text())),
    }
}

// ---- resources ----

fn rpc_text(e: RawError) -> String {
    e.text().to_string()
}

fn with_server(items: Option<&Json>, server: &str, keys: &[&str]) -> Vec<Json> {
    items.and_then(|a| a.as_arr()).map(|a| a.as_slice()).unwrap_or(&[]).iter().map(|it| {
        let mut o = Json::obj().with("server", server);
        if let Json::Obj(m) = pick(it, keys) {
            for (k, v) in m {
                o = o.with(&k, v);
            }
        }
        o
    }).collect()
}

/// `list_mcp_resources` / `list_mcp_resource_templates` (arguments checked): one server's page,
/// or every server's items (all pages; servers that fail are left out).
pub fn list(servers: &Servers, tool: &str, server: Option<&str>, cursor: Option<&str>, abort: &AtomicBool) -> Result<Json, String> {
    let (method, key, keys) = if tool == "list_mcp_resources" { ("resources/list", "resources", RESOURCE) } else { ("resources/templates/list", "resourceTemplates", TEMPLATE) };
    let params = |c: Option<&str>| match c {
        Some(c) => Json::obj().with("cursor", c),
        None => Json::obj(),
    };
    if let Some(name) = server {
        let s = servers.list.iter().find(|m| m.name == name).ok_or_else(|| format!("unknown MCP server '{name}' for the selected environment"))?;
        let r = s.request_raw(method, params(cursor), abort).map_err(|e| format!("{method} failed: {method} failed for `{name}`: {}", rpc_text(e)))?;
        let mut o = Json::obj().with("server", name).with(key, Json::Arr(with_server(r.get(key), name, keys)));
        if let Some(c) = r.str("nextCursor") {
            o = o.with("nextCursor", c);
        }
        return Ok(Json::Str(o.to_string()));
    }
    let mut all = Vec::new();
    for s in &servers.list {
        let mut cur: Option<String> = None;
        let mut items = Vec::new();
        loop {
            match s.request_raw(method, params(cur.as_deref()), abort) {
                Ok(r) => {
                    items.extend(with_server(r.get(key), &s.name, keys));
                    match r.str("nextCursor") {
                        Some(c) if Some(c) != cur.as_deref() => cur = Some(c.to_string()),
                        _ => break,
                    }
                }
                Err(_) => {
                    items.clear();
                    break;
                }
            }
        }
        all.extend(items);
    }
    Ok(Json::Str(Json::obj().with(key, Json::Arr(all)).to_string()))
}

/// `read_mcp_resource` (arguments checked).
pub fn read(servers: &Servers, server: &str, uri: &str, abort: &AtomicBool) -> Result<Json, String> {
    let s = servers.list.iter().find(|m| m.name == server).ok_or_else(|| format!("unknown MCP server '{server}' for the selected environment"))?;
    let r = s.request_raw("resources/read", Json::obj().with("uri", uri), abort).map_err(|e| format!("resources/read failed: resources/read failed for `{server}` ({uri}): {}", rpc_text(e)))?;
    let contents: Vec<Json> = r.get("contents").and_then(|a| a.as_arr()).map(|a| a.as_slice()).unwrap_or(&[]).iter().map(|c| if c.get("blob").is_some() { pick(c, &["uri", "mimeType", "blob", "_meta"]) } else { pick(c, &["uri", "mimeType", "text", "_meta"]) }).collect();
    Ok(Json::Str(Json::obj().with("server", server).with("uri", uri).with("contents", Json::Arr(contents)).to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEARCH: &str = r##"{"type": "object", "properties": {
         "query": {"type": "string", "description": "Words to look for."},
         "limit": {"type": "integer", "description": "At most this many hits.\n\n  Default 5.  ", "default": 5},
         "kind": {"enum": ["guide", "api", "faq"]},
         "lang": {"const": "en"},
         "tags": {"type": "array", "items": {"type": "string"}},
         "range": {"type": "object", "properties": {"from": {"type": "number"}, "to": {"type": ["number", "null"]}}, "required": ["from"], "additionalProperties": false},
         "filter": {"anyOf": [{"type": "string"}, {"$ref": "#/$defs/Filter"}]},
         "flags": {"type": "array"},
         "meta-data": {"type": "object", "additionalProperties": {"type": "string"}}},
         "required": ["query"],
         "$defs": {"Filter": {"type": "object", "properties": {"field": {"type": "string"}, "value": {}}}, "Unused": {"type": "string"}}}"##;
    const OUT: &str = r#"{"type": "object", "properties": {"hits": {"type": "array", "items": {"type": "object", "properties": {"id": {"type": "string"}, "score": {"type": "number"}}, "required": ["id", "score"]}}}, "required": ["hits"]}"#;

    #[test]
    fn declaration_as_codex_renders_it() {
        // cap-mcp, request 4: ALL_TOOLS' mcp__docs__search declaration
        let input = input_schema(&Json::parse(SEARCH).unwrap()).unwrap();
        let sig = signature("mcp__docs__search", &input, Some(&Json::parse(OUT).unwrap()));
        assert_eq!(sig, "mcp__docs__search(args: {\n  filter?: string | { field?: string; value?: unknown; };\n  flags?: Array<string>;\n  kind?: \"guide\" | \"api\" | \"faq\";\n  lang?: \"en\";\n  // At most this many hits.\n  // Default 5.\n  limit?: number;\n  \"meta-data\"?: { [key: string]: string; };\n  // Words to look for.\n  query: string;\n  range?: { from: number; to?: number | null; };\n  tags?: Array<string>;\n}): Promise<CallToolResult<{ hits: Array<{ id: string; score: number; }>; }>>;");
        assert!(input.get("$defs").unwrap().get("Unused").is_none());
        let empty = input_schema(&Json::parse(r#"{"type":"object"}"#).unwrap()).unwrap();
        assert_eq!(signature("mcp__docs__get_item", &empty, None), "mcp__docs__get_item(args: { [key: string]: unknown; }): Promise<CallToolResult>;");
        let click = input_schema(&Json::parse(r#"{"type":"object","properties":{"pid":{"type":"integer"},"x":{"type":"number"},"y":{"type":"number"}},"required":["pid"]}"#).unwrap()).unwrap();
        assert_eq!(signature("mcp__cua_driver_mcp__click", &click, None), "mcp__cua_driver_mcp__click(args: { pid: number; x?: number; y?: number; }): Promise<CallToolResult>;");
    }

    #[test]
    fn names() {
        assert_eq!(format!("mcp__{}", sanitize_name("cua-driver-mcp")), "mcp__cua_driver_mcp");
        assert_eq!(identifier(&code_mode_name("mcp__docs", &sanitize_name("get.item"))), "mcp__docs__get_item");
        assert_eq!(code_mode_name("mcp__a_", "b"), "mcp__a_b");
        assert_eq!(identifier("9a-b"), "_a_b");
    }

    #[test]
    fn fragment() {
        let mut m = BTreeMap::new();
        m.insert("mcp__docs".to_string(), String::new());
        m.insert("mcp__cua_driver_mcp".to_string(), namespace_line("  Mock Cua Driver.  \nsecond line"));
        assert_eq!(tools_fragment(&m).unwrap(), "<tools>\nDeferred tool namespaces:\n- mcp__cua_driver_mcp: Mock Cua Driver.\n- mcp__docs\n</tools>");
        let long = namespace_line(&"x".repeat(300));
        assert_eq!(long.len(), 250);
        assert!(long.ends_with("xx..."));
        assert!(tools_fragment(&BTreeMap::new()).is_none());
        // over budget: descriptions are shared out a character at a time
        let mut m = BTreeMap::new();
        for i in 0..20 {
            m.insert(format!("mcp__s{i:02}"), "d".repeat(250));
        }
        let f = tools_fragment(&m).unwrap();
        assert!(f.len() <= 4096, "{}", f.len());
        assert!(f.contains("- mcp__s00: ddd") && f.contains("...\n"));
    }

    #[test]
    fn results() {
        let r = Json::parse(r#"{"_meta":{"t":1},"isError":true,"structuredContent":{"b":1,"a":2},"content":[{"text":"x","type":"text"},{"mimeType":"image/png","data":"AA==","type":"image"},{"name":"n","uri":"u","type":"resource_link"}]}"#).unwrap();
        assert_eq!(call_result(&r).to_string(), r#"{"content":[{"type":"text","text":"x"},{"type":"image","data":"AA==","mimeType":"image/png"},{"type":"resource_link","uri":"u","name":"n"}],"structuredContent":{"b":1,"a":2},"isError":true}"#);
        assert_eq!(call_error("docs", "fail", "Mcp error: -32000: docs backend is down").to_string(), r#"{"content":[{"type":"text","text":"tool call error: tool call failed for `docs/fail`\n\nCaused by:\n    Mcp error: -32000: docs backend is down"}],"isError":true}"#);
    }

    #[test]
    fn schema_edges() {
        // bool schemas, inferred types, const, items defaults
        let s = input_schema(&Json::parse(r#"{"properties":{"a":true,"b":{"minimum":1},"c":{"items":{}},"d":{"format":"date"},"e":{"anyOf":[{"type":"string"},{"type":"null"}]}}}"#).unwrap()).unwrap();
        assert_eq!(render_ts(&s, RENDER_MAX_BYTES), "{ a?: string; b?: number; c?: Array<unknown>; d?: string; e?: string | null; }");
        // allOf, and a $ref with siblings
        let s = input_schema(&Json::parse(r##"{"type":"object","properties":{"x":{"allOf":[{"enum":["a","b"]},{"type":"string"}]},"y":{"$ref":"#/$defs/P","description":""}},"$defs":{"P":{"type":"object","properties":{"n":{"type":"number"}}}}}"##).unwrap()).unwrap();
        assert_eq!(render_ts(&s, RENDER_MAX_BYTES), "{ x?: (\"a\" | \"b\") & string; y?: { n?: number; }; }");
        assert!(input_schema(&Json::parse(r#"{"type":"null"}"#).unwrap()).is_err());
    }
}
