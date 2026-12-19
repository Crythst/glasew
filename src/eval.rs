//! Expression evaluator used by the Gradle script loader.
//!
//! Values are intentionally simple: strings, numbers, booleans, lists, maps
//! and a handful of build-specific markers (file collections, platform
//! dependencies, project references and version-catalog plugin references).

use crate::catalog::VersionCatalog;
use crate::model::{file_url_to_path, Coord, ModuleId, Project};
use crate::script::{self, Block, Expr, Stmt};
use crate::util::glob_match;
use anyhow::{anyhow, bail, Context, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub enum Value {
    Null,
    Bool(bool),
    Regex(String),
    Match(Vec<String>),
    Num(i64),
    Str(String),
    List(Vec<Value>),
    Map(Vec<(String, Value)>),
    File(PathBuf),
    Files(Vec<PathBuf>),
    ProjectRef(String),
    Platform {
        notation: String,
        enforced: bool,
    },
    Plugin {
        id: String,
        version: Option<String>,
        apply: bool,
    },
    Unknown(String),
}

impl Value {
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    pub fn truthy(&self) -> bool {
        match self {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::Num(n) => *n != 0,
            Value::Str(s) => !s.is_empty(),
            Value::List(items) => !items.is_empty(),
            Value::Map(items) => !items.is_empty(),
            Value::Files(items) => !items.is_empty(),
            _ => true,
        }
    }

    pub fn stringify(&self) -> String {
        match self {
            Value::Null => String::new(),
            Value::Bool(b) => b.to_string(),
            Value::Regex(pattern) => format!("/{}/", pattern),
            Value::Match(groups) => groups.join(""),
            Value::Num(n) => n.to_string(),
            Value::Str(s) => s.clone(),
            Value::File(p) => p.to_string_lossy().to_string(),
            Value::Unknown(s) => s.clone(),
            Value::List(items) => items
                .iter()
                .map(|v| v.stringify())
                .collect::<Vec<_>>()
                .join(","),
            Value::Map(items) => items
                .iter()
                .map(|(k, v)| format!("{}:{}", k, v.stringify()))
                .collect::<Vec<_>>()
                .join(","),
            Value::Files(items) => items
                .iter()
                .map(|p| p.to_string_lossy().to_string())
                .collect::<Vec<_>>()
                .join(":"),
            Value::ProjectRef(p) => format!("project {}", p),
            Value::Platform { notation, .. } => notation.clone(),
            Value::Plugin { id, version, .. } => match version {
                Some(v) => format!("{}:{}", id, v),
                None => id.clone(),
            },
        }
    }

    pub fn as_num(&self) -> Option<i64> {
        match self {
            Value::Num(n) => Some(*n),
            Value::Str(s) => s.trim().parse::<i64>().ok(),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            Value::Str(s) => match s.trim().to_ascii_lowercase().as_str() {
                "true" => Some(true),
                "false" => Some(false),
                _ => None,
            },
            _ => None,
        }
    }

    pub fn map_get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Map(items) => items.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
}

/// Known global namespaces that should stay symbolic when they have not been
/// resolved to a concrete value yet.
fn is_namespace(name: &str) -> bool {
    matches!(
        name,
        "project"
            | "rootProject"
            | "libs"
            | "JavaVersion"
            | "JavaLanguageVersion"
            | "layout"
            | "sourceSets"
            | "tasks"
            | "System"
            | "providers"
            | "ext"
            | "gradle"
            | "dependencies"
            | "configurations"
            | "repositories"
            | "buildscript"
    )
}

pub struct EvalCtx<'a> {
    pub project: &'a mut Project,
    pub catalog: &'a VersionCatalog,
    pub gradle_props: &'a BTreeMap<String, String>,
    pub system_props: &'a BTreeMap<String, String>,
    pub root_name: &'a str,
    /// Extra properties of the root project, visible from subprojects via
    /// `rootProject.ext.name`.
    pub root_extras: Option<&'a BTreeMap<String, Value>>,
    locals: BTreeMap<String, Value>,
}

impl<'a> EvalCtx<'a> {
    pub fn new(
        project: &'a mut Project,
        catalog: &'a VersionCatalog,
        gradle_props: &'a BTreeMap<String, String>,
        system_props: &'a BTreeMap<String, String>,
        root_name: &'a str,
    ) -> Self {
        Self {
            project,
            catalog,
            gradle_props,
            system_props,
            root_name,
            root_extras: None,
            locals: BTreeMap::new(),
        }
    }

    pub fn with_root_extras(mut self, extras: &'a BTreeMap<String, Value>) -> Self {
        self.root_extras = Some(extras);
        self
    }

    pub fn eval(&mut self, expr: &Expr) -> Result<Value> {
        match expr {
            Expr::Str { value, interpolate } => {
                if *interpolate {
                    Ok(Value::Str(self.interpolate(value)?))
                } else {
                    Ok(Value::Str(value.replace('\u{1}', "$")))
                }
            }
            Expr::Num(raw) => {
                let cleaned = raw.replace('_', "");
                let cleaned = cleaned.trim_end_matches(['L', 'l', 'f', 'F', 'd', 'D']);
                if cleaned.contains('.') {
                    // Groovy/Kotlin decimal literals are commonly used for
                    // versions and Java compatibility: `version = 1.0`,
                    // `sourceCompatibility = 1.8`. Keep them as strings so
                    // no precision or meaning is lost.
                    Ok(Value::Str(cleaned.to_string()))
                } else if let Ok(n) = cleaned.parse::<i64>() {
                    Ok(Value::Num(n))
                } else {
                    Ok(Value::Unknown(raw.clone()))
                }
            }
            Expr::Regex(pattern) => Ok(Value::Regex(pattern.clone())),
            Expr::Bool(b) => Ok(Value::Bool(*b)),
            Expr::Null => Ok(Value::Null),
            Expr::List(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(self.eval(item)?);
                }
                Ok(Value::List(out))
            }
            Expr::Map(entries) => {
                let mut out = Vec::with_capacity(entries.len());
                for (key, value) in entries {
                    let key_val = self.eval(key)?;
                    let val = self.eval(value)?;
                    out.push((key_val.stringify(), val));
                }
                Ok(Value::Map(out))
            }
            Expr::Ident(name) => Ok(self.lookup_ident(name)),
            Expr::Member { .. } | Expr::Index { .. } => {
                if let Some(path) = expr.static_path() {
                    if let Some(value) = self.resolve_path_value(&path)? {
                        return Ok(value);
                    }
                    // Resolve dotted access on script variables/maps held in the
                    // local or extra-property scope (for example `ENV.GITHUB_ACTIONS`
                    // where `def ENV = System.getenv()` is a map).
                    if let Expr::Member { name, .. } = expr {
                        if path.len() >= 2 {
                            if let Some(base) = self.locals.get(&path[0]).cloned() {
                                if matches!(base, Value::Map(_) | Value::List(_) | Value::Files(_))
                                {
                                    let mut value = base;
                                    for segment in &path[1..path.len() - 1] {
                                        value = lookup_member(value, segment);
                                    }
                                    return Ok(lookup_member(value, name));
                                }
                            }
                            if let Some(base) = self.project.extra.get(&path[0]).cloned() {
                                if matches!(base, Value::Map(_) | Value::List(_) | Value::Files(_))
                                {
                                    let mut value = base;
                                    for segment in &path[1..path.len() - 1] {
                                        value = lookup_member(value, segment);
                                    }
                                    return Ok(lookup_member(value, name));
                                }
                            }
                        }
                    }
                    return Ok(Value::Unknown(path.join(".")));
                }
                match expr {
                    Expr::Member { object, name } => {
                        let base = self.eval(object)?;
                        if name == "text" {
                            if let Value::File(path) = &base {
                                let text = std::fs::read_to_string(path).with_context(|| {
                                    format!("failed to read {}", path.display())
                                })?;
                                return Ok(Value::Str(text));
                            }
                            if let Value::Str(raw) | Value::Unknown(raw) = &base {
                                let path = self.abs_path_str(raw);
                                let text = std::fs::read_to_string(&path).with_context(|| {
                                    format!("failed to read {}", path.display())
                                })?;
                                return Ok(Value::Str(text));
                            }
                        }
                        if matches!(
                            name.as_str(),
                            "absolutePath" | "getAbsolutePath" | "path" | "getPath"
                        ) {
                            match &base {
                                Value::File(path) => {
                                    return Ok(Value::Str(
                                        path.to_string_lossy().to_string(),
                                    ));
                                }
                                Value::Str(raw) => return Ok(Value::Str(raw.clone())),
                                _ => {}
                            }
                        }
                        Ok(lookup_member(base, name))
                    }
                    Expr::Index { object, index } => {
                        let idx = self.eval(index)?;
                        let base = self.eval(object)?;
                        Ok(index_value(base, &idx))
                    }
                    _ => unreachable!(),
                }
            }
            Expr::Call {
                callee,
                args,
                block,
            } => self.eval_call(callee, args, block.as_ref()),
            Expr::Keyword { receiver, .. } => self.eval(receiver),
            Expr::Typed { object, .. } => self.eval(object),
            Expr::Unary { op, expr } => {
                let val = self.eval(expr)?;
                match op.as_str() {
                    "!" => Ok(Value::Bool(!val.truthy())),
                    "-" => Ok(Value::Num(-val.as_num().unwrap_or(0))),
                    "+" => Ok(val),
                    _ => Ok(Value::Null),
                }
            }
            Expr::Binary { op, left, right } => self.eval_binary(op, left, right),
            Expr::Ternary {
                cond,
                then_expr,
                else_expr,
            } => {
                let c = self.eval(cond)?;
                if c.truthy() {
                    self.eval(then_expr)
                } else {
                    self.eval(else_expr)
                }
            }
            Expr::Elvis { left, right } => {
                let l = self.eval(left)?;
                if l.truthy() {
                    Ok(l)
                } else {
                    self.eval(right)
                }
            }
            Expr::Closure(_) => Ok(Value::Null),
            Expr::Cast { expr, type_name } => {
                let value = self.eval(expr)?;
                Ok(cast_value(value, type_name))
            }
        }
    }

    fn eval_binary(&mut self, op: &str, left: &Expr, right: &Expr) -> Result<Value> {
        match op {
            "&&" => {
                let l = self.eval(left)?;
                if !l.truthy() {
                    return Ok(Value::Bool(false));
                }
                let r = self.eval(right)?;
                return Ok(Value::Bool(r.truthy()));
            }
            "||" => {
                let l = self.eval(left)?;
                if l.truthy() {
                    return Ok(Value::Bool(true));
                }
                let r = self.eval(right)?;
                return Ok(Value::Bool(r.truthy()));
            }
            _ => {}
        }
        let l = self.eval(left)?;
        let r = self.eval(right)?;
        match op {
            "=~" | "==~" | "!~" => {
                let text = l.stringify();
                let pattern = match &r {
                    Value::Regex(p) => p.clone(),
                    other => other.stringify(),
                };
                let re = regex::Regex::new(&pattern)
                    .with_context(|| format!("invalid regex /{}/", pattern))?;
                if op == "==~" {
                    let full = re
                        .find(&text)
                        .map(|m| m.start() == 0 && m.end() == text.len())
                        .unwrap_or(false);
                    return Ok(Value::Bool(full));
                }
                let matched = re.is_match(&text);
                if op == "!~" {
                    return Ok(Value::Bool(!matched));
                }
                return Ok(match re.captures(&text) {
                    Some(caps) => Value::Match(
                        caps.iter()
                            .map(|m| m.map(|m| m.as_str().to_string()).unwrap_or_default())
                            .collect(),
                    ),
                    None => Value::Null,
                });
            }
            "+" => match (&l, &r) {
                (Value::Num(a), Value::Num(b)) => Ok(Value::Num(a + b)),
                (Value::List(a), Value::List(b)) => {
                    let mut out = a.clone();
                    out.extend(b.iter().cloned());
                    Ok(Value::List(out))
                }
                (Value::Files(a), Value::Files(b)) => {
                    let mut out = a.clone();
                    out.extend(b.iter().cloned());
                    Ok(Value::Files(out))
                }
                _ => Ok(Value::Str(format!("{}{}", l.stringify(), r.stringify()))),
            },
            "-" => match (&l, &r) {
                // Groovy `String - String` removes the first occurrence.
                (Value::Str(a), Value::Str(b)) => Ok(Value::Str(if b.is_empty() {
                    a.clone()
                } else {
                    a.replacen(b, "", 1)
                })),
                _ => Ok(Value::Num(
                    l.as_num().unwrap_or(0) - r.as_num().unwrap_or(0),
                )),
            },
            "*" => Ok(Value::Num(
                l.as_num().unwrap_or(0) * r.as_num().unwrap_or(0),
            )),
            "/" => {
                let d = r.as_num().unwrap_or(0);
                if d == 0 {
                    bail!("division by zero in build script");
                }
                Ok(Value::Num(l.as_num().unwrap_or(0) / d))
            }
            "%" => {
                let d = r.as_num().unwrap_or(0);
                if d == 0 {
                    bail!("division by zero in build script");
                }
                Ok(Value::Num(l.as_num().unwrap_or(0) % d))
            }
            "to" => Ok(Value::Map(vec![(l.stringify(), r)])),
            "==" => Ok(Value::Bool(l.stringify() == r.stringify())),
            "!=" => Ok(Value::Bool(l.stringify() != r.stringify())),
            _ => Ok(Value::Null),
        }
    }

    fn lookup_ident(&self, name: &str) -> Value {
        if let Some(v) = self.locals.get(name) {
            return v.clone();
        }
        match name {
            "version" => Value::Str(self.project.version_string()),
            "group" => Value::Str(self.project.group.clone().unwrap_or_default()),
            "name" => Value::Str(self.project.name.clone()),
            "path" => Value::Str(self.project.path.clone()),
            "description" => Value::Str(self.project.description.clone().unwrap_or_default()),
            "buildDir" => Value::File(self.project.build_dir()),
            "projectDir" | "rootDir" => Value::File(self.project.dir.clone()),
            "mainClass" => match &self.project.application.main_class {
                Some(m) => Value::Str(m.clone()),
                None => Value::Null,
            },
            "mainClassName" => match &self.project.application.main_class {
                Some(m) => Value::Str(m.clone()),
                None => Value::Null,
            },
            "applicationName" => match &self.project.application.application_name {
                Some(n) => Value::Str(n.clone()),
                None => Value::Str(self.project.name.clone()),
            },
            _ => {
                if let Some(v) = self.project.extra.get(name) {
                    return v.clone();
                }
                if let Some(v) = self.property_value(name) {
                    return v;
                }
                if is_namespace(name) {
                    Value::Unknown(name.to_string())
                } else {
                    Value::Null
                }
            }
        }
    }

    /// Look up a Gradle property: extra properties first, then project
    /// properties, then `gradle.properties` / `-P` / environment values.
    pub fn property_value(&self, key: &str) -> Option<Value> {
        match key {
            "version" => return Some(Value::Str(self.project.version_string())),
            "group" => return Some(Value::Str(self.project.group.clone().unwrap_or_default())),
            "name" => return Some(Value::Str(self.project.name.clone())),
            "path" => return Some(Value::Str(self.project.path.clone())),
            "description" => {
                return Some(Value::Str(
                    self.project.description.clone().unwrap_or_default(),
                ))
            }
            "projectDir" => return Some(Value::File(self.project.dir.clone())),
            "buildDir" => return Some(Value::File(self.project.build_dir())),
            _ => {}
        }
        if let Some(v) = self.project.extra.get(key) {
            return Some(v.clone());
        }
        if let Some(v) = self.gradle_props.get(key) {
            return Some(Value::Str(v.clone()));
        }
        None
    }

    fn resolve_path_value(&mut self, path: &[String]) -> Result<Option<Value>> {
        if path.is_empty() {
            return Ok(None);
        }
        // Version catalog references: libs.versions.x / libs.bundles.x /
        // libs.plugins.x / libs.x
        if path[0] == "libs" {
            if path.len() == 1 {
                return Ok(None);
            }
            let rest = &path[1..];
            match rest[0].as_str() {
                "versions" => {
                    let alias = &rest[1..];
                    let value = self.catalog.version(alias).ok_or_else(|| {
                        anyhow!(
                            "unknown version catalog version alias '{}'",
                            alias.join(".")
                        )
                    })?;
                    return Ok(Some(Value::Str(value.to_string())));
                }
                "bundles" => {
                    let alias = &rest[1..];
                    let coords = self.catalog.bundle(alias).ok_or_else(|| {
                        anyhow!("unknown version catalog bundle '{}'", alias.join("."))
                    })?;
                    return Ok(Some(Value::List(
                        coords.iter().map(|c| Value::Str(c.clone())).collect(),
                    )));
                }
                "plugins" => {
                    let alias = &rest[1..];
                    let plugin = self.catalog.plugin(alias).ok_or_else(|| {
                        anyhow!("unknown version catalog plugin alias '{}'", alias.join("."))
                    })?;
                    return Ok(Some(Value::Plugin {
                        id: plugin.id.clone(),
                        version: plugin.version.clone(),
                        apply: true,
                    }));
                }
                _ => {
                    let coord = self.catalog.library(rest).ok_or_else(|| {
                        anyhow!("unknown version catalog library alias '{}'", rest.join("."))
                    })?;
                    return Ok(Some(Value::Str(coord.to_string())));
                }
            }
        }
        if path[0] == "JavaVersion" {
            if path.len() == 2 {
                let name = &path[1];
                if let Some(rest) = name.strip_prefix("VERSION_") {
                    if let Some(v) = parse_java_version_constant(rest) {
                        return Ok(Some(Value::Num(v as i64)));
                    }
                }
            }
            return Ok(None);
        }
        if path[0] == "base" && path.len() >= 2 && path[1] == "archivesName" {
            let name = self
                .project
                .jar
                .base_name
                .clone()
                .unwrap_or_else(|| self.project.name.clone());
            return Ok(Some(Value::Str(name)));
        }
        if path[0] == "project" || path[0] == "rootProject" {
            if path.len() == 1 {
                return Ok(None);
            }
            if path[0] == "rootProject" {
                if path[1] == "name" {
                    return Ok(Some(Value::Str(self.root_name.to_string())));
                }
                if path[1] == "ext" && path.len() >= 3 {
                    if let Some(extras) = self.root_extras {
                        if let Some(value) = extras.get(&path[2]) {
                            return Ok(Some(value.clone()));
                        }
                    }
                    return Ok(Some(
                        self.project
                            .extra
                            .get(&path[2])
                            .cloned()
                            .unwrap_or(Value::Null),
                    ));
                }
                if path[1] == "path" {
                    return Ok(Some(Value::Str(":".into())));
                }
                if self.project.path == ":" {
                    // rootProject on the root project refers to the same project
                    return self.resolve_project_member(&path[1..]);
                }
                return Ok(None);
            }
            return self.resolve_project_member(&path[1..]);
        }
        if path[0] == "inputs" && path.len() >= 3 && path[1] == "properties" {
            let key = format!("inputs.properties.{}", path[2..].join("."));
            return Ok(self.project.extra.get(&key).cloned());
        }
        if path[0] == "ext" && path.len() == 2 {
            return Ok(Some(
                self.project
                    .extra
                    .get(&path[1])
                    .cloned()
                    .unwrap_or(Value::Null),
            ));
        }
        if path[0] == "layout" && path.len() == 2 {
            if path[1] == "buildDirectory" {
                return Ok(Some(Value::File(self.project.build_dir())));
            }
            if path[1] == "projectDirectory" {
                return Ok(Some(Value::File(self.project.dir.clone())));
            }
            return Ok(None);
        }
        Ok(None)
    }

    fn resolve_project_member(&mut self, rest: &[String]) -> Result<Option<Value>> {
        if rest.is_empty() {
            return Ok(None);
        }
        if rest.len() >= 2 && rest[0] == "base" && rest[1] == "archivesName" {
            let name = self
                .project
                .jar
                .base_name
                .clone()
                .unwrap_or_else(|| self.project.name.clone());
            return Ok(Some(Value::Str(name)));
        }
        if rest[0] == "ext" && rest.len() >= 2 {
            return Ok(Some(
                self.project
                    .extra
                    .get(&rest[1])
                    .cloned()
                    .unwrap_or(Value::Null),
            ));
        }
        let value = match rest[0].as_str() {
            "version" => Some(Value::Str(self.project.version_string())),
            "group" => Some(Value::Str(self.project.group.clone().unwrap_or_default())),
            "name" => Some(Value::Str(self.project.name.clone())),
            "path" => Some(Value::Str(self.project.path.clone())),
            "description" => Some(Value::Str(
                self.project.description.clone().unwrap_or_default(),
            )),
            "projectDir" => Some(Value::File(self.project.dir.clone())),
            "buildDir" => Some(Value::File(self.project.build_dir())),
            "buildDirectory" => Some(Value::File(self.project.build_dir())),
            other => self.property_value(other),
        };
        Ok(value)
    }

    fn interpolate(&mut self, raw: &str) -> Result<String> {
        let chars: Vec<char> = raw.chars().collect();
        let mut out = String::new();
        let mut i = 0;
        while i < chars.len() {
            let ch = chars[i];
            if ch == '\u{1}' {
                out.push('$');
                i += 1;
                continue;
            }
            if ch != '$' {
                out.push(ch);
                i += 1;
                continue;
            }
            // ${expression}
            if chars.get(i + 1) == Some(&'{') {
                let mut depth = 1usize;
                let mut j = i + 2;
                while j < chars.len() && depth > 0 {
                    match chars[j] {
                        '{' => depth += 1,
                        '}' => depth -= 1,
                        _ => {}
                    }
                    j += 1;
                }
                if depth != 0 {
                    bail!("unterminated ${{...}} in string");
                }
                let inner: String = chars[i + 2..j - 1].iter().collect();
                let expr = script::parse_expression(inner.trim())
                    .with_context(|| format!("invalid interpolation `${{{}}}`", inner))?;
                let value = self.eval(&expr)?;
                if value.is_null() {
                    bail!("could not resolve `${{{}}}` in string interpolation", inner);
                }
                out.push_str(&value.stringify());
                i = j;
                continue;
            }
            // $identifier(.identifier)*
            let start = i + 1;
            if start < chars.len() && (chars[start].is_alphabetic() || chars[start] == '_') {
                let mut j = start;
                while j < chars.len() && (chars[j].is_alphanumeric() || chars[j] == '_') {
                    j += 1;
                }
                // dotted property path
                loop {
                    if chars.get(j) == Some(&'.') {
                        let mut k = j + 1;
                        if k < chars.len() && (chars[k].is_alphabetic() || chars[k] == '_') {
                            while k < chars.len() && (chars[k].is_alphanumeric() || chars[k] == '_')
                            {
                                k += 1;
                            }
                            j = k;
                        } else {
                            break;
                        }
                    } else {
                        break;
                    }
                }
                let path: String = chars[start..j].iter().collect();
                let expr = script::parse_expression(&path)?;
                let value = self.eval(&expr)?;
                if value.is_null() {
                    bail!("could not resolve `${}` in string interpolation", path);
                }
                out.push_str(&value.stringify());
                i = j;
                continue;
            }
            out.push('$');
            i += 1;
        }
        Ok(out.replace('\u{1}', "$"))
    }

    fn eval_args(&mut self, args: &[Expr]) -> Result<Vec<Value>> {
        let mut out = Vec::with_capacity(args.len());
        for arg in args {
            out.push(self.eval(arg)?);
        }
        Ok(out)
    }

    fn eval_provider_call(
        &mut self,
        callee: &Expr,
        args: &[Expr],
        block: Option<&Block>,
    ) -> Option<Result<Option<Value>>> {
        let Expr::Member { object, name } = callee else {
            return None;
        };
        match name.as_str() {
            "map" => {
                let base = self.eval_provider_call_expr(object)?;
                return Some(match base {
                    Ok(Some(v)) => match block {
                        Some(block) => self
                            .eval_closure_with_arg(block, v)
                            .map(|value| Some(value)),
                        None => Ok(Some(v)),
                    },
                    Ok(None) => Ok(None),
                    Err(e) => Err(e),
                });
            }
            "getOrElse" | "orElse" => {
                let base = self.eval_provider_call_expr(object)?;
                return Some(match base {
                    Ok(Some(v)) => Ok(Some(v)),
                    Ok(None) => match args.first() {
                        Some(default) => self.eval(default).map(Some),
                        None => Ok(None),
                    },
                    Err(e) => Err(e),
                });
            }
            "getOrNull" | "orNull" | "get" => {
                let base = self.eval_provider_call_expr(object)?;
                return Some(base);
            }
            _ => {}
        }
        if let Some(path) = callee.static_path() {
            let joined = path.join(".");
            if joined == "providers.gradleProperty" || joined == "project.providers.gradleProperty"
            {
                let values = match self.eval_args(args) {
                    Ok(v) => v,
                    Err(e) => return Some(Err(e)),
                };
                let key = values.first().map(|v| v.stringify()).unwrap_or_default();
                let present = self.property_value(&key).filter(|v| !v.is_null());
                return Some(Ok(present));
            }
        }
        None
    }

    fn eval_provider_call_expr(&mut self, expr: &Expr) -> Option<Result<Option<Value>>> {
        let Expr::Call {
            callee,
            args,
            block,
        } = expr
        else {
            return None;
        };
        if let Expr::Member { name, .. } = callee.as_ref() {
            if matches!(
                name.as_str(),
                "map" | "getOrElse" | "orElse" | "getOrNull" | "orNull" | "get"
            ) {
                return self.eval_provider_call(callee, args, block.as_ref());
            }
        }
        if let Some(path) = callee.static_path() {
            let joined = path.join(".");
            if joined == "providers.gradleProperty" || joined == "project.providers.gradleProperty"
            {
                let values = match self.eval_args(args) {
                    Ok(v) => v,
                    Err(e) => return Some(Err(e)),
                };
                let key = values.first().map(|v| v.stringify()).unwrap_or_default();
                let present = self.property_value(&key).filter(|v| !v.is_null());
                return Some(Ok(present));
            }
        }
        None
    }

    fn eval_closure_with_arg(&mut self, block: &Block, arg: Value) -> Result<Value> {
        let previous = self.locals.clone();
        self.locals.insert("it".to_string(), arg);
        let result = (|| -> Result<Value> {
            let mut result = Value::Null;
            for stmt in &block.stmts {
                match stmt {
                    Stmt::Expr(expr) => result = self.eval(expr)?,
                    Stmt::Assign { target, value, .. } => {
                        let value = self.eval(value)?;
                        if let Some(path) = target.static_path() {
                            if path.len() == 1 {
                                self.locals.insert(path[0].clone(), value.clone());
                            }
                        }
                        result = value;
                    }
                    _ => {}
                }
            }
            Ok(result)
        })();
        self.locals = previous;
        result
    }

    fn eval_call(&mut self, callee: &Expr, args: &[Expr], block: Option<&Block>) -> Result<Value> {
        // Any expression's `.toString()` behaves like Groovy/Kotlin.
        if let Expr::Member { object, name } = callee {
            if name == "toString" {
                let value = self.eval(object)?;
                return Ok(Value::Str(value.stringify()));
            }
        }
        // Provider chains such as
        // providers.gradleProperty('autoTest').map { it.toBoolean() }.getOrElse(false)
        if let Some(result) = self.eval_provider_call(callee, args, block) {
            return match result {
                Ok(Some(v)) => Ok(v),
                Ok(None) => Ok(Value::Null),
                Err(e) => Err(e),
            };
        }
        // Common String methods used in build scripts.
        if let Expr::Member { object, name } = callee {
            match name.as_str() {
                "toLowerCase" | "toUpperCase" | "trim" | "contains" | "startsWith" | "endsWith"
                | "equals" | "equalsIgnoreCase" | "toBoolean" | "toInteger" | "toInt"
                | "toLong" => {
                    let value = self.eval(object)?;
                    let text = value.stringify();
                    let result = match name.as_str() {
                        "toLowerCase" => Value::Str(text.to_lowercase()),
                        "toUpperCase" => Value::Str(text.to_uppercase()),
                        "trim" => Value::Str(text.trim().to_string()),
                        "contains" | "startsWith" | "endsWith" | "equals" | "equalsIgnoreCase" => {
                            let other = match args.first() {
                                Some(arg) => self.eval(arg)?.stringify(),
                                None => String::new(),
                            };
                            let answer = match name.as_str() {
                                "contains" => text.contains(&other),
                                "startsWith" => text.starts_with(&other),
                                "endsWith" => text.ends_with(&other),
                                "equals" => text == other,
                                "equalsIgnoreCase" => text.eq_ignore_ascii_case(&other),
                                _ => false,
                            };
                            Value::Bool(answer)
                        }
                        "toBoolean" => Value::Bool(value.as_bool().unwrap_or(false)),
                        "toInteger" | "toInt" | "toLong" => Value::Num(
                            text.trim()
                                .parse::<i64>()
                                .unwrap_or_else(|_| value.as_num().unwrap_or(0)),
                        ),
                        _ => Value::Null,
                    };
                    return Ok(result);
                }
                _ => {}
            }
        }
        // providers.gradleProperty("x").getOrElse(default)
        if let Expr::Member { object, name } = callee {
            if name == "getOrElse" || name == "orElse" {
                if let Expr::Call {
                    callee: inner_callee,
                    args: inner_args,
                    ..
                } = object.as_ref()
                {
                    if let Some(inner_path) = inner_callee.static_path() {
                        let joined = inner_path.join(".");
                        if joined == "providers.gradleProperty"
                            || joined == "project.providers.gradleProperty"
                        {
                            let values = self.eval_args(inner_args)?;
                            if let Some(key) = values.first().map(|v| v.stringify()) {
                                if let Some(v) = self.property_value(&key) {
                                    if !v.is_null() {
                                        return Ok(v);
                                    }
                                }
                            }
                            return match args.first() {
                                Some(default) => self.eval(default),
                                None => Ok(Value::Null),
                            };
                        }
                    }
                }
            }
        }
        // Common methods on files / providers / layout values. These appear
        // in real build scripts around optional file dependencies and custom
        // task configuration.
        if let Expr::Member { object, name } = callee {
            if args.is_empty() {
                match name.as_str() {
                    "isFile" | "exists" | "isDirectory" => {
                        let value = self.eval(object)?;
                        let path = match value {
                            Value::File(p) => Some(p),
                            Value::Str(s) | Value::Unknown(s) => Some(self.abs_path_str(&s)),
                            _ => None,
                        };
                        let answer = match (name.as_str(), path) {
                            ("isFile", Some(p)) => p.is_file(),
                            ("exists", Some(p)) => p.exists(),
                            ("isDirectory", Some(p)) => p.is_dir(),
                            _ => false,
                        };
                        return Ok(Value::Bool(answer));
                    }
                    "getAbsolutePath" | "getPath" | "absolutePath" => {
                        let value = self.eval(object)?;
                        match value {
                            Value::File(p) => {
                                return Ok(Value::Str(p.to_string_lossy().to_string()))
                            }
                            Value::Str(s) => return Ok(Value::Str(s)),
                            _ => {}
                        }
                    }
                    "asFile" => {
                        let value = self.eval(object)?;
                        match value {
                            Value::File(p) => return Ok(Value::File(p)),
                            Value::Str(s) | Value::Unknown(s) => {
                                return Ok(Value::File(self.abs_path_str(&s)))
                            }
                            _ => {}
                        }
                    }
                    "get" | "getOrNull" | "orNull" => {
                        // Keep catalog error semantics for libs.*.get().
                        let is_libs = object
                            .static_path()
                            .and_then(|p| p.first().cloned())
                            .map(|s| s == "libs")
                            .unwrap_or(false);
                        if !is_libs {
                            let value = self.eval(object)?;
                            if !value.is_null() {
                                return Ok(value);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        // providers.gradleProperty("x").get() / .getOrNull()
        if let Expr::Member { object, name } = callee {
            if name == "get" || name == "getOrNull" || name == "orNull" {
                if let Expr::Call {
                    callee: inner_callee,
                    args: inner_args,
                    ..
                } = object.as_ref()
                {
                    if let Some(inner_path) = inner_callee.static_path() {
                        let joined = inner_path.join(".");
                        if joined == "providers.gradleProperty"
                            || joined == "project.providers.gradleProperty"
                        {
                            let values = self.eval_args(inner_args)?;
                            if let Some(key) = values.first().map(|v| v.stringify()) {
                                return Ok(self.property_value(&key).unwrap_or(Value::Null));
                            }
                        }
                    }
                }
            }
        }

        if let Some(path) = callee.static_path() {
            // libs.foo.get() and similar
            if (path
                .last()
                .map(|s| s == "get" || s == "getOrNull")
                .unwrap_or(false))
                && path.first().map(|s| s == "libs").unwrap_or(false)
            {
                let base = &path[..path.len() - 1];
                let resolved = self.resolve_path_value(base);
                match resolved {
                    Ok(Some(v)) => return Ok(v),
                    Ok(None) => return Ok(Value::Null),
                    Err(e) => {
                        if path.last().map(|s| s == "getOrNull").unwrap_or(false) {
                            return Ok(Value::Null);
                        }
                        return Err(e);
                    }
                }
            }
            let joined = path.join(".");
            match joined.as_str() {
                "uri" => {
                    let values = self.eval_args(args)?;
                    let s = values.first().map(|v| v.stringify()).unwrap_or_default();
                    return Ok(Value::Str(s));
                }
                "file" | "rootProject.file" | "project.file" => {
                    let values = self.eval_args(args)?;
                    let s = values.first().map(|v| v.stringify()).unwrap_or_default();
                    if joined == "rootProject.file" {
                        let raw = Path::new(s.trim());
                        if raw.is_absolute() {
                            return Ok(Value::File(raw.to_path_buf()));
                        }
                        return Ok(Value::File(self.root_dir().join(raw)));
                    }
                    return Ok(Value::File(self.abs_path_str(&s)));
                }
                "files" => {
                    return self.eval_files(args);
                }
                "fileTree" => {
                    return self.eval_file_tree(args, block);
                }
                "platform" | "enforcedPlatform" => {
                    let values = self.eval_args(args)?;
                    let notation = values.first().map(|v| v.stringify()).unwrap_or_default();
                    return Ok(Value::Platform {
                        notation,
                        enforced: joined == "enforcedPlatform",
                    });
                }
                "project" => {
                    let values = self.eval_args(args)?;
                    let mut path_value: Option<String> = None;
                    let mut project_path: Option<String> = None;
                    for v in &values {
                        match v {
                            Value::Map(_) => {
                                if let Some(p) = v.map_get("path") {
                                    project_path = Some(p.stringify());
                                }
                            }
                            _ => path_value = Some(v.stringify()),
                        }
                    }
                    let raw = project_path.or(path_value).unwrap_or_else(|| ":".into());
                    return Ok(Value::ProjectRef(normalize_project_path(&raw)));
                }
                "base.archivesName.get" | "project.base.archivesName.get" => {
                    let name = self
                        .project
                        .jar
                        .base_name
                        .clone()
                        .unwrap_or_else(|| self.project.name.clone());
                    return Ok(Value::Str(name));
                }
                "JavaLanguageVersion.of" => {
                    let values = self.eval_args(args)?;
                    let n = values.first().and_then(|v| v.as_num()).unwrap_or(0);
                    return Ok(Value::Num(n));
                }
                "JavaVersion.toVersion" => {
                    let values = self.eval_args(args)?;
                    let s = values.first().map(|v| v.stringify()).unwrap_or_default();
                    let major = s
                        .trim_start_matches("1.")
                        .split('.')
                        .next()
                        .and_then(|x| x.parse::<i64>().ok())
                        .unwrap_or(0);
                    return Ok(Value::Num(major));
                }
                "JavaVersion.current" => {
                    let major = crate::jdk::active_jdk()
                        .map(|j| j.version as i64)
                        .unwrap_or(0);
                    return Ok(Value::Num(major));
                }
                "System.getenv" => {
                    if args.is_empty() {
                        return Ok(Value::Map(
                            std::env::vars().map(|(k, v)| (k, Value::Str(v))).collect(),
                        ));
                    }
                    let values = self.eval_args(args)?;
                    let key = values.first().map(|v| v.stringify()).unwrap_or_default();
                    return Ok(std::env::var(&key).map(Value::Str).unwrap_or(Value::Null));
                }
                "System.getProperty" => {
                    let values = self.eval_args(args)?;
                    let key = values.first().map(|v| v.stringify()).unwrap_or_default();
                    return Ok(self
                        .system_property(&key)
                        .map(Value::Str)
                        .unwrap_or(Value::Null));
                }
                "findProperty" | "project.findProperty" | "rootProject.findProperty" => {
                    let values = self.eval_args(args)?;
                    let key = values.first().map(|v| v.stringify()).unwrap_or_default();
                    return Ok(self.property_value(&key).unwrap_or(Value::Null));
                }
                "layout.buildDirectory.dir" | "layout.buildDirectory.file" => {
                    let values = self.eval_args(args)?;
                    let rel = values.first().map(|v| v.stringify()).unwrap_or_default();
                    return Ok(Value::File(self.project.build_dir().join(rel)));
                }
                "layout.projectDirectory.dir" | "layout.projectDirectory.file" => {
                    let values = self.eval_args(args)?;
                    let rel = values.first().map(|v| v.stringify()).unwrap_or_default();
                    return Ok(Value::File(self.project.dir.join(rel)));
                }
                _ => {}
            }
        }
        let label = script::expr_label(&Expr::Call {
            callee: Box::new(callee.clone()),
            args: Vec::new(),
            block: None,
        });
        // A call on a map or file collection is not supported; keep it
        // symbolic so harmless chained calls can be ignored by the loader.
        Ok(Value::Unknown(label))
    }

    fn root_dir(&self) -> PathBuf {
        let mut dir = self.project.dir.as_path();
        loop {
            if dir.join("settings.gradle").is_file() || dir.join("settings.gradle.kts").is_file() {
                return dir.to_path_buf();
            }
            match dir.parent() {
                Some(parent) => dir = parent,
                None => break,
            }
        }
        self.project.dir.clone()
    }

    fn system_property(&self, key: &str) -> Option<String> {
        if let Some(value) = self.system_props.get(key) {
            return Some(value.clone());
        }
        match key {
            "os.name" => Some(
                match std::env::consts::OS {
                    "linux" => "Linux",
                    "macos" => "Mac OS X",
                    "windows" => "Windows",
                    other => other,
                }
                .to_string(),
            ),
            "os.arch" => Some(std::env::consts::ARCH.to_string()),
            "os.version" => Some(std::env::consts::OS.to_string()),
            "file.separator" => Some(std::path::MAIN_SEPARATOR.to_string()),
            "path.separator" => Some(if cfg!(windows) { ";" } else { ":" }.to_string()),
            "line.separator" => Some("\n".to_string()),
            "user.dir" => std::env::current_dir()
                .ok()
                .map(|p| p.to_string_lossy().to_string()),
            "user.home" => std::env::var("HOME").ok(),
            "user.name" => std::env::var("USER").ok(),
            _ => None,
        }
    }

    pub fn abs_path_str(&self, raw: &str) -> PathBuf {
        let raw = raw.trim();
        if let Some(rest) = raw.strip_prefix("file://") {
            if let Some(path) = file_url_to_path(&format!("file://{}", rest)) {
                return path;
            }
        }
        let path = Path::new(raw);
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.project.dir.join(path)
        }
    }

    fn eval_files(&mut self, args: &[Expr]) -> Result<Value> {
        let mut paths = Vec::new();
        for arg in args {
            let value = self.eval(arg)?;
            self.collect_file_values(value, &mut paths)?;
        }
        Ok(Value::Files(paths))
    }

    fn collect_file_values(&self, value: Value, out: &mut Vec<PathBuf>) -> Result<()> {
        match value {
            Value::File(p) => out.push(p),
            Value::Files(list) => out.extend(list),
            Value::List(items) => {
                for item in items {
                    self.collect_file_values(item, out)?;
                }
            }
            Value::Str(s) | Value::Unknown(s) => out.push(self.abs_path_str(&s)),
            Value::Null => {}
            other => bail!("unsupported file collection element: {}", other.stringify()),
        }
        Ok(())
    }

    fn eval_file_tree(&mut self, args: &[Expr], block: Option<&Block>) -> Result<Value> {
        let values = self.eval_args(args)?;
        let mut includes = Vec::new();
        let mut excludes = Vec::new();
        let base = match values.first() {
            Some(Value::Map(_)) => {
                let map = values.first().unwrap();
                if let Some(dir) = map.map_get("dir") {
                    self.abs_path_str(&dir.stringify())
                } else {
                    self.project.dir.clone()
                }
            }
            Some(Value::File(p)) => p.clone(),
            Some(v) => self.abs_path_str(&v.stringify()),
            None => self.project.dir.clone(),
        };
        if let Some(Value::Map(_)) = values.first() {
            let map = values.first().unwrap();
            for key in ["include", "includes"] {
                if let Some(v) = map.map_get(key) {
                    flatten_strings(v.clone(), &mut includes);
                }
            }
            for key in ["exclude", "excludes"] {
                if let Some(v) = map.map_get(key) {
                    flatten_strings(v.clone(), &mut excludes);
                }
            }
        }
        if let Some(block) = block {
            for stmt in &block.stmts {
                if let crate::script::Stmt::Expr(Expr::Call { callee, args, .. }) = stmt {
                    if let Some(path) = callee.static_path() {
                        let joined = path.join(".");
                        if joined == "include" || joined == "exclude" {
                            let target = if joined == "include" {
                                &mut includes
                            } else {
                                &mut excludes
                            };
                            let vals = self.eval_args(args)?;
                            let mut strings = Vec::new();
                            for v in vals {
                                flatten_strings(v, &mut strings);
                            }
                            target.extend(strings);
                        }
                    }
                }
            }
        }
        let mut files = Vec::new();
        if base.is_dir() {
            let mut all = Vec::new();
            crate::util::collect_files(&base, &mut all);
            all.sort();
            for file in all {
                let rel = file
                    .strip_prefix(&base)
                    .map(|p| p.to_string_lossy().replace('\\', "/"))
                    .unwrap_or_default();
                let included = includes.is_empty() || includes.iter().any(|p| glob_match(p, &rel));
                let excluded = excludes.iter().any(|p| glob_match(p, &rel));
                if included && !excluded {
                    files.push(file);
                }
            }
        }
        Ok(Value::Files(files))
    }
}

fn cast_value(value: Value, type_name: &str) -> Value {
    match type_name {
        "int" | "Integer" | "long" | "Long" | "short" | "Short" | "byte" | "Byte" => {
            let n = value
                .as_num()
                .or_else(|| value.stringify().trim().parse::<i64>().ok())
                .unwrap_or(0);
            Value::Num(n)
        }
        "String" => Value::Str(value.stringify()),
        "boolean" | "Boolean" => Value::Bool(value.truthy()),
        _ => value,
    }
}

pub fn flatten_strings(value: Value, out: &mut Vec<String>) {
    match value {
        Value::List(items) => {
            for item in items {
                flatten_strings(item, out);
            }
        }
        Value::Null => {}
        other => out.push(other.stringify()),
    }
}

fn index_value(base: Value, idx: &Value) -> Value {
    match base {
        Value::List(items) => {
            let Some(n) = idx.as_num() else {
                return Value::Null;
            };
            if n >= 0 {
                items.get(n as usize).cloned().unwrap_or(Value::Null)
            } else {
                let pos = items.len() as i64 + n;
                if pos >= 0 {
                    items.get(pos as usize).cloned().unwrap_or(Value::Null)
                } else {
                    Value::Null
                }
            }
        }
        Value::Match(groups) => {
            let n = idx.as_num().unwrap_or(-1);
            if n == 0 {
                Value::List(groups.into_iter().map(Value::Str).collect())
            } else {
                Value::Null
            }
        }
        Value::Map(items) => {
            let key = idx.stringify();
            items
                .into_iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v)
                .unwrap_or(Value::Null)
        }
        Value::Files(items) => {
            let Some(n) = idx.as_num() else {
                return Value::Null;
            };
            if n >= 0 {
                items
                    .get(n as usize)
                    .cloned()
                    .map(Value::File)
                    .unwrap_or(Value::Null)
            } else {
                Value::Null
            }
        }
        _ => Value::Null,
    }
}

fn lookup_member(base: Value, member: &str) -> Value {
    match base {
        Value::Map(items) => items
            .into_iter()
            .find(|(k, _)| k == member)
            .map(|(_, v)| v)
            .unwrap_or(Value::Null),
        Value::Unknown(root) => {
            if root == "JavaVersion" {
                if let Some(rest) = member.strip_prefix("VERSION_") {
                    if let Some(v) = parse_java_version_constant(rest) {
                        return Value::Num(v as i64);
                    }
                }
            }
            Value::Unknown(format!("{}.{}", root, member))
        }
        Value::Str(root) => Value::Unknown(format!("{}.{}", root, member)),
        Value::Match(_) => index_value(base, &Value::Str(member.to_string())),
        _ => Value::Null,
    }
}

fn parse_java_version_constant(rest: &str) -> Option<u32> {
    if let Some(minor) = rest.strip_prefix("1_") {
        minor.parse::<u32>().ok()
    } else {
        rest.parse::<u32>().ok()
    }
}

pub fn normalize_project_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == ":" {
        return ":".to_string();
    }
    let mut path = String::from(":");
    let cleaned = trimmed.trim_start_matches(':').trim_end_matches(':');
    let parts: Vec<&str> = cleaned.split(':').filter(|s| !s.is_empty()).collect();
    path.push_str(&parts.join(":"));
    path
}

/// Parse `group:name:version[:classifier][@ext]`.
pub fn parse_module_notation(notation: &str) -> Result<Coord> {
    let (coords, ext) = match notation.rsplit_once('@') {
        Some((left, right)) if !right.is_empty() && left.contains(':') => {
            (left, Some(right.to_string()))
        }
        _ => (notation, None),
    };
    let parts: Vec<&str> = coords.split(':').collect();
    if parts.len() < 2 || parts.len() > 4 {
        bail!(
            "invalid dependency notation '{}' (expected group:name:version)",
            notation
        );
    }
    let group = parts[0].trim();
    let name = parts[1].trim();
    if group.is_empty() || name.is_empty() {
        bail!(
            "invalid dependency notation '{}' (empty group or module)",
            notation
        );
    }
    let version = parts
        .get(2)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let classifier = parts
        .get(3)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    Ok(Coord {
        module: ModuleId::new(group, name),
        version,
        classifier,
        ext,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notation() {
        let c = parse_module_notation("com.google.guava:guava:33.3.1-jre").unwrap();
        assert_eq!(c.module.group, "com.google.guava");
        assert_eq!(c.version.as_deref(), Some("33.3.1-jre"));
        assert!(c.classifier.is_none());
        let c = parse_module_notation(
            "io.netty:netty-transport-native-epoll:4.1.100.Final:linux-x86_64",
        )
        .unwrap();
        assert_eq!(c.classifier.as_deref(), Some("linux-x86_64"));
        let c = parse_module_notation("g:a:1.0@zip").unwrap();
        assert_eq!(c.ext.as_deref(), Some("zip"));
        let c = parse_module_notation("g:a").unwrap();
        assert!(c.version.is_none());
    }
}
