//! Verus output evaluation and source boundary auditing.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    path::Path,
    str::FromStr,
};

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{self, MapAccess, SeqAccess, Visitor},
};
use syn::{Attribute, ImplItem, Item, Meta, TraitItem, visit::Visit};

use super::manifest::{TARGET, VERUS_COMMIT, VERUS_TOOLCHAIN, VERUS_VERSION, VerifiedPackage};

#[derive(Debug, Clone, PartialEq)]
pub enum JValue {
    Null,
    Bool(bool),
    Number(serde_json::Number),
    String(String),
    Array(Vec<JValue>),
    Object(BTreeMap<String, JValue>),
}

impl JValue {
    fn object(&self) -> Option<&BTreeMap<String, JValue>> {
        match self {
            Self::Object(value) => Some(value),
            _ => None,
        }
    }

    fn array(&self) -> Option<&[JValue]> {
        match self {
            Self::Array(value) => Some(value),
            _ => None,
        }
    }

    fn string(&self) -> Option<&str> {
        match self {
            Self::String(value) => Some(value),
            _ => None,
        }
    }

    fn bool(&self) -> Option<bool> {
        match self {
            Self::Bool(value) => Some(*value),
            _ => None,
        }
    }

    fn integer(&self) -> Option<i64> {
        match self {
            Self::Number(value) => value.as_i64(),
            _ => None,
        }
    }

    fn get(&self, key: &str) -> Option<&JValue> {
        self.object()?.get(key)
    }
}

impl fmt::Display for JValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null => write!(f, "null"),
            Self::Bool(value) => write!(f, "{value}"),
            Self::Number(value) => write!(f, "{value}"),
            Self::String(value) => write!(f, "{value:?}"),
            Self::Array(values) => {
                write!(f, "[")?;
                for (index, value) in values.iter().enumerate() {
                    if index > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{value}")?;
                }
                write!(f, "]")
            }
            Self::Object(values) => write!(f, "{{...{} fields}}", values.len()),
        }
    }
}

impl<'de> Deserialize<'de> for JValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ValueVisitor;

        impl<'de> Visitor<'de> for ValueVisitor {
            type Value = JValue;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON value")
            }

            fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
                Ok(JValue::Bool(value))
            }

            fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
                Ok(JValue::Number(value.into()))
            }

            fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
                Ok(JValue::Number(value.into()))
            }

            fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                serde_json::Number::from_f64(value)
                    .map(JValue::Number)
                    .ok_or_else(|| E::custom("non-finite JSON number"))
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
                Ok(JValue::String(value.to_string()))
            }

            fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
                Ok(JValue::String(value))
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(JValue::Null)
            }

            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(JValue::Null)
            }

            fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
            where
                D: Deserializer<'de>,
            {
                JValue::deserialize(deserializer)
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut values = Vec::new();
                while let Some(value) = seq.next_element::<JValue>()? {
                    values.push(value);
                }
                Ok(JValue::Array(values))
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut values = BTreeMap::new();
                while let Some(key) = map.next_key::<String>()? {
                    if values.contains_key(&key) {
                        return Err(de::Error::custom(format!(
                            "duplicate JSON object field `{key}`"
                        )));
                    }
                    let value = map.next_value::<JValue>()?;
                    values.insert(key, value);
                }
                Ok(JValue::Object(values))
            }
        }

        deserializer.deserialize_any(ValueVisitor)
    }
}

pub fn parse_root_report(stdout: &str) -> Result<JValue, String> {
    let mut pos = 0;
    while pos < stdout.len() {
        let rest = &stdout[pos..];
        let trimmed = rest.trim_start_matches(char::is_whitespace);
        let consumed = rest.len() - trimmed.len();
        if trimmed.starts_with("verification results::") {
            let Some(newline) = trimmed.find('\n') else {
                return Err("unterminated verification summary".to_string());
            };
            let line = trimmed[..newline].trim();
            let suffix = line
                .strip_prefix("verification results:: ")
                .ok_or_else(|| format!("malformed verification summary `{line}`"))?;
            let Some((verified, errors)) = suffix.split_once(" verified, ") else {
                return Err(format!("malformed verification summary `{line}`"));
            };
            if verified.parse::<usize>().is_err() || errors != "0 errors" {
                return Err(format!(
                    "root verification summary reported errors: `{line}`"
                ));
            }
            pos += consumed + newline + 1;
        } else {
            break;
        }
    }
    let rest = &stdout[pos..];
    if rest.trim().is_empty() {
        return Err("missing Verus JSON root report".to_string());
    }
    let mut deserializer = serde_json::Deserializer::from_str(rest);
    let value = JValue::deserialize(&mut deserializer)
        .map_err(|error| format!("invalid Verus JSON root report: {error}"))?;
    deserializer
        .end()
        .map_err(|error| format!("trailing data after Verus JSON root report: {error}"))?;
    Ok(value)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct Finding {
    pub category: String,
    pub message: String,
}

impl Finding {
    pub fn new(category: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            category: category.into(),
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SourceAudit {
    pub trust_uses: Vec<String>,
    pub authorized_trusts: Vec<String>,
    pub exclusions: Vec<String>,
    pub findings: Vec<Finding>,
}

const STRONG_TRUST_MARKERS: &[&str] = &[
    "assume",
    "admit",
    "axiom",
    "assume_specification",
    "assume_termination",
    "assume_external_impl",
    "assume_compatibility_with_trait_spec",
    "assume_unsupported_attributes",
    "externals_available_without_declaration",
    "external_body",
    "external_fn_specification",
    "external_type_specification",
];
const EXTERNAL_TRAIT_MARKERS: &[&str] =
    &["external_trait_specification", "external_trait_extension"];

fn collect_tokens(
    tokens: TokenStream,
    idents: &mut BTreeSet<String>,
    include_macros: &mut BTreeSet<String>,
) {
    let mut iter = tokens.into_iter().peekable();
    while let Some(token) = iter.next() {
        match token {
            TokenTree::Ident(ident) => {
                let name = ident.to_string();
                if name == "include"
                    && let Some(TokenTree::Punct(punct)) = iter.peek()
                    && punct.as_char() == '!'
                {
                    include_macros.insert(name.clone());
                }
                idents.insert(name);
            }
            TokenTree::Group(group) => {
                collect_tokens(group.stream(), idents, include_macros);
            }
            TokenTree::Punct(_) | TokenTree::Literal(_) => {}
        }
    }
}

fn token_attribute_has_path(tokens: TokenStream) -> bool {
    let mut idents = Vec::new();
    fn collect(tokens: TokenStream, idents: &mut Vec<String>) {
        for token in tokens {
            match token {
                TokenTree::Ident(ident) => idents.push(ident.to_string()),
                TokenTree::Group(group) => collect(group.stream(), idents),
                TokenTree::Punct(_) | TokenTree::Literal(_) => {}
            }
        }
    }
    collect(tokens, &mut idents);
    idents.iter().any(|ident| ident == "path")
}

fn standalone_trust_marker(ident: &proc_macro2::Ident) -> Option<&'static str> {
    if ident == "trusted" {
        return Some("trusted");
    }
    if ident == "external" {
        return Some("external");
    }
    let name = ident.to_string();
    EXTERNAL_TRAIT_MARKERS
        .iter()
        .copied()
        .find(|marker| *marker == name)
}

fn forwarded_attribute_trust_argument(tokens: &[TokenTree]) -> Option<&'static str> {
    let mut segment: Vec<&TokenTree> = Vec::new();
    for token in tokens {
        if matches!(token, TokenTree::Punct(punct) if punct.as_char() == ',') {
            if segment.len() == 1
                && let TokenTree::Ident(ident) = segment[0]
                && let Some(kind) = standalone_trust_marker(ident)
            {
                return Some(kind);
            }
            segment.clear();
        } else {
            segment.push(token);
        }
    }
    if segment.len() == 1
        && let TokenTree::Ident(ident) = segment[0]
    {
        return standalone_trust_marker(ident);
    }
    None
}

fn forwarded_path_argument(tokens: &[TokenTree]) -> bool {
    let mut segment: Vec<&TokenTree> = Vec::new();
    for token in tokens {
        if matches!(token, TokenTree::Punct(punct) if punct.as_char() == ',') {
            if matches!(
                segment.as_slice(),
                [TokenTree::Ident(ident), TokenTree::Punct(punct), ..]
                    if *ident == "path" && punct.as_char() == '='
            ) {
                return true;
            }
            segment.clear();
        } else {
            segment.push(token);
        }
    }
    matches!(
        segment.as_slice(),
        [TokenTree::Ident(ident), TokenTree::Punct(punct), ..]
            if *ident == "path" && punct.as_char() == '='
    )
}

fn qualified_trust_after(tokens: &[TokenTree], index: usize) -> Option<&'static str> {
    let TokenTree::Ident(ident) = &tokens[index] else {
        return None;
    };
    if ident != "verifier" && ident != "verus_verify" {
        return None;
    }
    let colon_one = tokens.get(index + 1)?;
    let colon_two = tokens.get(index + 2)?;
    let name = match tokens.get(index + 3)? {
        TokenTree::Ident(name) => name.to_string(),
        _ => return None,
    };
    if !matches!(colon_one, TokenTree::Punct(punct) if punct.as_char() == ':')
        || !matches!(colon_two, TokenTree::Punct(punct) if punct.as_char() == ':')
    {
        return None;
    }
    if matches!(name.as_str(), "external" | "trusted") {
        return Some(if name == "external" {
            "external"
        } else {
            "trusted"
        });
    }
    EXTERNAL_TRAIT_MARKERS
        .iter()
        .copied()
        .find(|marker| *marker == name)
}

fn token_attribute_trust(tokens: TokenStream) -> Option<&'static str> {
    let mut idents = Vec::new();
    fn collect(tokens: TokenStream, idents: &mut Vec<String>) {
        for token in tokens {
            match token {
                TokenTree::Ident(ident) => idents.push(ident.to_string()),
                TokenTree::Group(group) => collect(group.stream(), idents),
                TokenTree::Punct(_) | TokenTree::Literal(_) => {}
            }
        }
    }
    collect(tokens, &mut idents);
    if idents.iter().any(|ident| ident == "trusted") {
        return Some("trusted");
    }
    if idents.iter().any(|ident| ident == "external") {
        return Some("external");
    }
    STRONG_TRUST_MARKERS
        .iter()
        .chain(EXTERNAL_TRAIT_MARKERS)
        .copied()
        .find(|marker| idents.iter().any(|ident| ident == marker))
}

fn qualified_name(crate_name: &str, module_path: &[String], name: &str) -> String {
    let mut parts = vec![crate_name.to_string()];
    parts.extend(module_path.iter().cloned());
    parts.push(name.to_string());
    parts.join("::")
}

fn trait_name_after(tokens: &[TokenTree], start: usize) -> Option<String> {
    let mut index = start;
    while index < tokens.len() {
        if let TokenTree::Ident(ident) = &tokens[index]
            && ident == "trait"
            && let Some(TokenTree::Ident(name)) = tokens.get(index + 1)
        {
            return Some(name.to_string());
        }
        index += 1;
    }
    None
}

fn record_trust_attribute(
    kind: &str,
    target: Option<&str>,
    relative: &Path,
    audit: &mut SourceAudit,
    allowed_external_traits: &BTreeSet<String>,
) {
    if matches!(
        kind,
        "external_trait_specification" | "external_trait_extension"
    ) && target.is_some_and(|target| allowed_external_traits.contains(target))
    {
        let target = target.unwrap_or_default();
        audit
            .authorized_trusts
            .push(format!("{}: {kind} at {target}", relative.display()));
        return;
    }
    audit
        .trust_uses
        .push(format!("{}: {kind}", relative.display()));
    audit.findings.push(Finding::new(
        "trust",
        match target {
            Some(target) => format!(
                "unresolved Verus trust attribute `{kind}` at {target} in {}",
                relative.display()
            ),
            None => format!(
                "unresolved Verus trust attribute `{kind}` in {}",
                relative.display()
            ),
        },
    ));
}

fn scan_tokens_for_trust(source: &str, relative: &Path, audit: &mut SourceAudit) {
    let Ok(tokens) = TokenStream::from_str(source) else {
        audit.findings.push(Finding::new(
            "incomplete",
            format!("cannot tokenize Rust source {}", relative.display()),
        ));
        return;
    };
    let mut idents = BTreeSet::new();
    let mut include_macros = BTreeSet::new();
    collect_tokens(tokens, &mut idents, &mut include_macros);
    if !include_macros.is_empty() {
        audit.findings.push(Finding::new(
            "incomplete",
            format!("cannot resolve include! in {}", relative.display()),
        ));
    }
    for ident in idents {
        if STRONG_TRUST_MARKERS.contains(&ident.as_str()) {
            audit
                .trust_uses
                .push(format!("{}: {ident}", relative.display()));
        }
    }
}

fn collect_attribute_idents(attr: &Attribute, idents: &mut BTreeSet<String>) {
    for segment in &attr.path().segments {
        idents.insert(segment.ident.to_string());
    }
    match &attr.meta {
        Meta::Path(_) => {}
        Meta::List(list) => {
            collect_tokens_from_stream(list.tokens.clone(), idents);
        }
        Meta::NameValue(value) => {
            // String literals are intentionally ignored; only identifiers matter.
            if let syn::Expr::Path(path) = &value.value {
                for segment in &path.path.segments {
                    idents.insert(segment.ident.to_string());
                }
            }
        }
    }
}

fn collect_tokens_from_stream(tokens: TokenStream, idents: &mut BTreeSet<String>) {
    for token in tokens {
        match token {
            TokenTree::Ident(ident) => {
                idents.insert(ident.to_string());
            }
            TokenTree::Group(group) => {
                collect_tokens_from_stream(group.stream(), idents);
            }
            TokenTree::Punct(_) | TokenTree::Literal(_) => {}
        }
    }
}

fn attribute_trust_kind(attr: &Attribute) -> Option<(&'static str, bool)> {
    let mut idents = BTreeSet::new();
    collect_attribute_idents(attr, &mut idents);
    let name = attr.path().segments.last()?.ident.to_string();
    if name == "path" {
        return None;
    }
    let has_verifier = idents.contains("verifier") || idents.contains("verus_verify");
    for marker in STRONG_TRUST_MARKERS.iter().chain(EXTERNAL_TRAIT_MARKERS) {
        if idents.contains(*marker) {
            return Some((marker, false));
        }
    }
    if has_verifier && idents.contains("external") {
        return Some(("external", true));
    }
    if has_verifier && idents.contains("trusted") {
        return Some(("trusted", false));
    }
    if name == "trusted" {
        return Some(("trusted", false));
    }
    if name == "external" {
        return Some(("external", true));
    }
    None
}

fn attribute_is_path_override(attr: &Attribute) -> bool {
    if attr.path().is_ident("path") {
        return true;
    }
    if attr.path().is_ident("cfg_attr") {
        let mut idents = BTreeSet::new();
        collect_attribute_idents(attr, &mut idents);
        return idents.contains("path");
    }
    false
}

fn impl_type_name(ty: &syn::Type) -> String {
    match ty {
        syn::Type::Path(path) => path
            .path
            .segments
            .last()
            .map(|segment| segment.ident.to_string())
            .unwrap_or_else(|| "<type>".to_string()),
        _ => "<type>".to_string(),
    }
}

struct WalkContext<'a> {
    crate_name: &'a str,
    module_path: Vec<String>,
    impl_stack: Vec<String>,
    allowed_exclusions: &'a BTreeSet<String>,
    allowed_external_traits: &'a BTreeSet<String>,
    audit: &'a mut SourceAudit,
    relative: &'a Path,
}

impl WalkContext<'_> {
    fn target_path(&self, function: Option<&str>) -> String {
        let mut parts = vec![self.crate_name.to_string()];
        parts.extend(self.module_path.iter().cloned());
        parts.extend(self.impl_stack.iter().cloned());
        if let Some(function) = function {
            parts.push(function.to_string());
        }
        parts.join("::")
    }

    fn check_attrs(&mut self, attrs: &[Attribute], function: Option<&str>) {
        for attr in attrs {
            if attribute_is_path_override(attr) {
                self.audit.findings.push(Finding::new(
                    "incomplete",
                    format!("cannot resolve #[path] in {}", self.relative.display()),
                ));
            }
            let Some((kind, is_exclusion)) = attribute_trust_kind(attr) else {
                continue;
            };
            if is_exclusion {
                let target = function.map(|name| self.target_path(Some(name)));
                let site = match &target {
                    Some(target) => format!("{}: {} -> {target}", self.relative.display(), kind),
                    None => format!("{}: {} -> <unknown>", self.relative.display(), kind),
                };
                if let Some(target) = target
                    && self.allowed_exclusions.contains(&target)
                {
                    self.audit.exclusions.push(target);
                    continue;
                }
                self.audit.exclusions.push(site.clone());
                self.audit.findings.push(Finding::new(
                    "trust",
                    format!("unauthorized or unresolved Verus exclusion: {site}"),
                ));
            } else {
                let target = self.target_path(function);
                record_trust_attribute(
                    kind,
                    Some(&target),
                    self.relative,
                    self.audit,
                    self.allowed_external_traits,
                );
            }
        }
    }

    fn walk_items(&mut self, items: &[Item]) {
        for item in items {
            match item {
                Item::Fn(function) => {
                    let name = function.sig.ident.to_string();
                    self.check_attrs(&function.attrs, Some(&name));
                    self.walk_block_items(&function.block);
                }
                Item::Mod(module) => {
                    self.check_attrs(&module.attrs, None);
                    self.module_path.push(module.ident.to_string());
                    if let Some((_, items)) = &module.content {
                        self.walk_items(items);
                    }
                    self.module_path.pop();
                }
                Item::Impl(implementation) => {
                    self.check_attrs(&implementation.attrs, None);
                    self.impl_stack
                        .push(impl_type_name(&implementation.self_ty));
                    for associated in &implementation.items {
                        match associated {
                            ImplItem::Fn(function) => {
                                let name = function.sig.ident.to_string();
                                self.check_attrs(&function.attrs, Some(&name));
                                self.walk_block_items(&function.block);
                            }
                            ImplItem::Const(item) => {
                                self.check_attrs(&item.attrs, None);
                                let mut visitor = NestedItemVisitor { context: self };
                                visitor.visit_expr(&item.expr);
                            }
                            ImplItem::Type(item) => {
                                self.check_attrs(&item.attrs, None);
                                let mut visitor = NestedItemVisitor { context: self };
                                visitor.visit_type(&item.ty);
                            }
                            ImplItem::Macro(item) => {
                                self.check_attrs(&item.attrs, None);
                                self.scan_macro_tokens(item.mac.tokens.clone());
                            }
                            _ => {}
                        }
                    }
                    self.impl_stack.pop();
                }
                Item::Trait(tr) => {
                    self.impl_stack.push(tr.ident.to_string());
                    self.check_attrs(&tr.attrs, None);
                    for associated in &tr.items {
                        match associated {
                            TraitItem::Fn(function) => {
                                let name = function.sig.ident.to_string();
                                self.check_attrs(&function.attrs, Some(&name));
                                if let Some(block) = &function.default {
                                    self.walk_block_items(block);
                                }
                            }
                            TraitItem::Const(item) => {
                                self.check_attrs(&item.attrs, None);
                                if let Some((_, expr)) = &item.default {
                                    let mut visitor = NestedItemVisitor { context: self };
                                    visitor.visit_expr(expr);
                                }
                            }
                            TraitItem::Type(item) => {
                                self.check_attrs(&item.attrs, None);
                            }
                            TraitItem::Macro(item) => {
                                self.check_attrs(&item.attrs, None);
                                self.scan_macro_tokens(item.mac.tokens.clone());
                            }
                            _ => {}
                        }
                    }
                    self.impl_stack.pop();
                }
                Item::Const(item) => {
                    self.check_attrs(&item.attrs, None);
                    let mut visitor = NestedItemVisitor { context: self };
                    visitor.visit_expr(&item.expr);
                }
                Item::Static(item) => {
                    self.check_attrs(&item.attrs, None);
                    let mut visitor = NestedItemVisitor { context: self };
                    visitor.visit_expr(&item.expr);
                }
                Item::Type(item) => {
                    self.check_attrs(&item.attrs, None);
                    let mut visitor = NestedItemVisitor { context: self };
                    visitor.visit_type(&item.ty);
                }
                Item::Struct(item) => {
                    self.check_attrs(&item.attrs, None);
                    for field in &item.fields {
                        let mut visitor = NestedItemVisitor { context: self };
                        visitor.visit_type(&field.ty);
                    }
                }
                Item::Enum(item) => {
                    self.check_attrs(&item.attrs, None);
                    for variant in &item.variants {
                        for field in &variant.fields {
                            let mut visitor = NestedItemVisitor { context: self };
                            visitor.visit_type(&field.ty);
                        }
                        if let Some((_, expr)) = &variant.discriminant {
                            let mut visitor = NestedItemVisitor { context: self };
                            visitor.visit_expr(expr);
                        }
                    }
                }
                Item::Union(item) => {
                    self.check_attrs(&item.attrs, None);
                    for field in &item.fields.named {
                        let mut visitor = NestedItemVisitor { context: self };
                        visitor.visit_type(&field.ty);
                    }
                }
                Item::ForeignMod(item) => self.check_attrs(&item.attrs, None),
                Item::Macro(item) => {
                    self.check_attrs(&item.attrs, None);
                    self.scan_macro_tokens(item.mac.tokens.clone());
                }
                Item::ExternCrate(item) => self.check_attrs(&item.attrs, None),
                Item::Use(item) => self.check_attrs(&item.attrs, None),
                _ => {}
            }
        }
    }

    fn scan_macro_tokens(&mut self, tokens: TokenStream) {
        let tokens = tokens.into_iter().collect::<Vec<_>>();
        if let Some(kind) = forwarded_attribute_trust_argument(&tokens) {
            record_trust_attribute(
                kind,
                None,
                self.relative,
                self.audit,
                self.allowed_external_traits,
            );
        }
        if forwarded_path_argument(&tokens) {
            self.audit.findings.push(Finding::new(
                "incomplete",
                format!(
                    "cannot resolve #[path] forwarded through macro tokens in {}",
                    self.relative.display()
                ),
            ));
        }
        let mut index = 0;
        while index < tokens.len() {
            match &tokens[index] {
                TokenTree::Punct(punct) if punct.as_char() == '#' => {
                    let mut next = index + 1;
                    if matches!(tokens.get(next), Some(TokenTree::Punct(punct)) if punct.as_char() == '!')
                    {
                        next += 1;
                    }
                    if let Some(TokenTree::Group(group)) = tokens.get(next) {
                        if group.delimiter() == Delimiter::Bracket {
                            if token_attribute_has_path(group.stream()) {
                                self.audit.findings.push(Finding::new(
                                    "incomplete",
                                    format!(
                                        "cannot resolve #[path] in macro tokens in {}",
                                        self.relative.display()
                                    ),
                                ));
                            }
                            if let Some(kind) = token_attribute_trust(group.stream()) {
                                let target = if matches!(
                                    kind,
                                    "external_trait_specification" | "external_trait_extension"
                                ) {
                                    trait_name_after(&tokens, next + 1).map(|name| {
                                        qualified_name(self.crate_name, &self.module_path, &name)
                                    })
                                } else {
                                    None
                                };
                                record_trust_attribute(
                                    kind,
                                    target.as_deref(),
                                    self.relative,
                                    self.audit,
                                    self.allowed_external_traits,
                                );
                            }
                        } else {
                            self.scan_macro_tokens(group.stream());
                        }
                        index = next + 1;
                        continue;
                    }
                }
                TokenTree::Group(group) => self.scan_macro_tokens(group.stream()),
                TokenTree::Ident(_) => {
                    if let Some(kind) = qualified_trust_after(&tokens, index) {
                        record_trust_attribute(
                            kind,
                            None,
                            self.relative,
                            self.audit,
                            self.allowed_external_traits,
                        );
                    }
                }
                TokenTree::Punct(_) | TokenTree::Literal(_) => {}
            }
            index += 1;
        }
    }

    fn walk_block_items(&mut self, block: &syn::Block) {
        for statement in &block.stmts {
            if let syn::Stmt::Item(item) = statement {
                self.walk_items(std::slice::from_ref(item));
            } else {
                let mut visitor = NestedItemVisitor { context: self };
                visitor.visit_stmt(statement);
            }
        }
    }
}

struct NestedItemVisitor<'a, 'b> {
    context: &'a mut WalkContext<'b>,
}

impl<'ast> Visit<'ast> for NestedItemVisitor<'_, '_> {
    fn visit_item(&mut self, item: &'ast Item) {
        self.context.walk_items(std::slice::from_ref(item));
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        self.context.scan_macro_tokens(mac.tokens.clone());
        syn::visit::visit_macro(self, mac);
    }
}

fn collect_rust_sources(
    directory: &Path,
    audit: &mut SourceAudit,
    files: &mut Vec<std::path::PathBuf>,
) {
    let read_dir = match std::fs::read_dir(directory) {
        Ok(read_dir) => read_dir,
        Err(error) => {
            audit.findings.push(Finding::new(
                "incomplete",
                format!(
                    "cannot read source directory {}: {error}",
                    directory.display()
                ),
            ));
            return;
        }
    };
    let mut entries = read_dir.filter_map(Result::ok).collect::<Vec<_>>();
    entries.sort_by_key(|entry| entry.path());
    for entry in entries {
        let path = entry.path();
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) => {
                audit.findings.push(Finding::new(
                    "incomplete",
                    format!("cannot inspect {}: {error}", path.display()),
                ));
                continue;
            }
        };
        if metadata.file_type().is_symlink() {
            audit.findings.push(Finding::new(
                "incomplete",
                format!("cannot audit symlink source {}", path.display()),
            ));
            continue;
        }
        if metadata.is_dir() {
            collect_rust_sources(&path, audit, files);
        } else if metadata.is_file()
            && path.extension().and_then(|extension| extension.to_str()) == Some("rs")
        {
            files.push(path);
        }
    }
}

fn module_from_source_path(path: &Path) -> Vec<String> {
    let mut parts = path
        .components()
        .filter_map(|component| component.as_os_str().to_str().map(str::to_string))
        .collect::<Vec<_>>();
    if let Some(last) = parts.last_mut()
        && let Some(stem) = last.strip_suffix(".rs")
    {
        if stem == "mod" || stem == "lib" || stem == "main" {
            parts.pop();
        } else {
            *last = stem.to_string();
        }
    }
    parts
}

pub fn audit_source(package: &VerifiedPackage) -> SourceAudit {
    let mut audit = SourceAudit::default();
    let allowed = package.exclusions.iter().cloned().collect::<BTreeSet<_>>();
    let allowed_external_traits = package
        .external_trait_specifications
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>();
    let src = package.manifest_dir.join("src");
    let mut files = Vec::new();
    collect_rust_sources(&src, &mut audit, &mut files);
    for path in files {
        let relative = path
            .strip_prefix(&package.manifest_dir)
            .unwrap_or(&path)
            .to_path_buf();
        let source = match std::fs::read_to_string(&path) {
            Ok(source) => source,
            Err(error) => {
                audit.findings.push(Finding::new(
                    "incomplete",
                    format!("cannot read source {}: {error}", relative.display()),
                ));
                continue;
            }
        };
        scan_tokens_for_trust(&source, &relative, &mut audit);
        let module_path = path
            .strip_prefix(&src)
            .map(module_from_source_path)
            .unwrap_or_default();
        let parsed = match syn::parse_file(&source) {
            Ok(parsed) => parsed,
            Err(error) => {
                audit.findings.push(Finding::new(
                    "incomplete",
                    format!("cannot parse Rust source {}: {error}", relative.display()),
                ));
                continue;
            }
        };
        let mut context = WalkContext {
            crate_name: &package.crate_name,
            module_path,
            impl_stack: Vec::new(),
            allowed_exclusions: &allowed,
            allowed_external_traits: &allowed_external_traits,
            audit: &mut audit,
            relative: &relative,
        };
        context.check_attrs(&parsed.attrs, None);
        context.walk_items(&parsed.items);
    }
    audit.trust_uses.sort();
    audit.trust_uses.dedup();
    audit.authorized_trusts.sort();
    audit.authorized_trusts.dedup();
    audit.exclusions.sort();
    audit.exclusions.dedup();
    audit.findings.sort();
    audit.findings.dedup();
    audit
}

const INCOMPLETE_MARKERS: &[&str] = &[
    "timeout",
    "timed out",
    "time limit",
    "rlimit",
    "resource limit",
    "out of memory",
    "killed",
    "interrupted",
    "unsupported",
    "not supported",
    "not currently supported",
    "vir error",
    "internal error",
    "did not finish",
];
const COUNTEREXAMPLE_MARKERS: &[&str] = &[
    "assertion failed",
    "postcondition not satisfied",
    "failed this postcondition",
    "precondition not satisfied",
    "invariant not satisfied",
    "arithmetic overflow",
    "index out of bounds",
    "failed proof",
    "counterexample",
];
const COMPILE_ERROR_MARKERS: &[&str] =
    &["could not compile", "error: expected", "mismatched types"];

fn classify_diagnostics(text: &str) -> Option<(&'static str, String)> {
    let lines = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    for (category, markers) in [
        ("incomplete", INCOMPLETE_MARKERS),
        ("counterexample", COUNTEREXAMPLE_MARKERS),
        ("unproved", COMPILE_ERROR_MARKERS),
    ] {
        if let Some(line) = lines.iter().find(|line| {
            let lower = line.to_lowercase();
            markers.iter().any(|marker| lower.contains(marker))
        }) {
            return Some((category, (*line).to_string()));
        }
    }
    None
}

#[derive(Debug, Clone, Serialize)]
pub struct PropertyReport {
    pub id: String,
    pub note: String,
    pub status: String,
    pub production: Vec<String>,
    pub proofs: Vec<String>,
    pub witnesses: Vec<String>,
    pub missing: Vec<String>,
    pub obligations: BTreeMap<String, Vec<String>>,
    pub failed_proof_notes: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Evaluation {
    pub findings: Vec<Finding>,
    pub properties: Vec<PropertyReport>,
    pub verified_functions: Vec<String>,
    pub trust_uses: Vec<String>,
    pub exclusion_sites: Vec<String>,
}

fn evaluate_metadata(doc: &JValue, findings: &mut Vec<Finding>) {
    let Some(verus) = doc.get("verus") else {
        findings.push(Finding::new(
            "invalid",
            "Verus report does not record tool versions",
        ));
        return;
    };
    if verus.object().is_none() {
        findings.push(Finding::new(
            "invalid",
            "Verus report does not record tool versions",
        ));
        return;
    }
    for (key, expected) in [
        ("version", VERUS_VERSION),
        ("commit", VERUS_COMMIT),
        ("profile", "release"),
    ] {
        if verus.get(key).and_then(JValue::string) != Some(expected) {
            findings.push(Finding::new(
                "invalid",
                format!(
                    "Verus {key} mismatch: {:?}, expected {expected:?}",
                    verus.get(key).and_then(JValue::string)
                ),
            ));
        }
    }
    let platform_ok = verus
        .get("platform")
        .and_then(JValue::object)
        .is_some_and(|platform| {
            platform.get("os").and_then(JValue::string) == Some("linux")
                && platform.get("arch").and_then(JValue::string) == Some("x86_64")
        });
    if !platform_ok {
        findings.push(Finding::new(
            "invalid",
            "Verus platform mismatch: expected linux/x86_64",
        ));
    }
    let toolchain = format!("{VERUS_TOOLCHAIN}-{TARGET}");
    let observed = verus.get("toolchain").and_then(JValue::string);
    if observed != Some(toolchain.as_str())
        && observed
            != Some(
                format!("{toolchain} (overridden by environment variable RUSTUP_TOOLCHAIN)")
                    .as_str(),
            )
    {
        findings.push(Finding::new(
            "invalid",
            format!("Verus toolchain mismatch: {observed:?}, expected {toolchain:?}"),
        ));
    }
}

fn evaluate_results(doc: &JValue, findings: &mut Vec<Finding>, diagnostic: Option<&str>) {
    let Some(results) = doc.get("verification-results") else {
        findings.push(Finding::new(
            "incomplete",
            "Verus report lacks verification-results",
        ));
        return;
    };
    let Some(results_object) = results.object() else {
        findings.push(Finding::new(
            "incomplete",
            "Verus report lacks verification-results",
        ));
        return;
    };
    for key in [
        "success",
        "encountered-error",
        "encountered-vir-error",
        "is-verifying-entire-crate",
    ] {
        if results_object.get(key).and_then(JValue::bool).is_none() {
            findings.push(Finding::new(
                "invalid",
                format!("Verus verification-results is missing a boolean {key:?}"),
            ));
        }
    }
    for key in ["errors", "verified"] {
        let value = results_object.get(key).and_then(JValue::integer);
        if !matches!(value, Some(value) if value >= 0) {
            findings.push(Finding::new(
                "invalid",
                format!("invalid Verus {key} count: {value:?}"),
            ));
        }
    }
    if results_object
        .get("encountered-vir-error")
        .and_then(JValue::bool)
        == Some(true)
    {
        findings.push(Finding::new("incomplete", "Verus encountered a VIR error"));
    }
    if results_object
        .get("is-verifying-entire-crate")
        .and_then(JValue::bool)
        != Some(true)
    {
        findings.push(Finding::new(
            "incomplete",
            "Verus did not verify the entire crate (focus/partial rejected)",
        ));
    }
    if results_object.get("success").and_then(JValue::bool) == Some(true)
        && results_object.get("verified").and_then(JValue::integer) == Some(0)
    {
        findings.push(Finding::new("incomplete", "Verus verified no functions"));
    }
    let success = results_object.get("success").and_then(JValue::bool);
    let errors = results_object.get("errors").and_then(JValue::integer);
    let encountered_error = results_object
        .get("encountered-error")
        .and_then(JValue::bool);
    if (success != Some(true) || errors != Some(0) || encountered_error != Some(false))
        && diagnostic.is_none()
    {
        findings.push(Finding::new(
            "unproved",
            format!("Verus did not report success with zero errors: {results}"),
        ));
    }
}

#[derive(Debug, Clone)]
struct FunctionEvidence {
    obligation_proof_notes: Vec<String>,
    failed_proof_notes: Vec<String>,
}

fn evaluate_functions(
    doc: &JValue,
    package: &VerifiedPackage,
    findings: &mut Vec<Finding>,
    diagnostic_category: Option<&str>,
) -> BTreeMap<String, FunctionEvidence> {
    let Some(details) = doc.get("func-details") else {
        findings.push(Finding::new(
            "incomplete",
            "Verus report lacks nonempty func-details; summary/model-only output rejected",
        ));
        return BTreeMap::new();
    };
    let Some(details_object) = details.object() else {
        findings.push(Finding::new(
            "incomplete",
            "Verus report lacks nonempty func-details; summary/model-only output rejected",
        ));
        return BTreeMap::new();
    };
    if details_object.is_empty() {
        findings.push(Finding::new(
            "incomplete",
            "Verus report lacks nonempty func-details; summary/model-only output rejected",
        ));
        return BTreeMap::new();
    }
    let mut functions = BTreeMap::new();
    for (name, evidence) in details_object {
        let Some(evidence_object) = evidence.object() else {
            findings.push(Finding::new(
                "invalid",
                format!("malformed func-details entry: {name:?}"),
            ));
            continue;
        };
        let mut valid = true;
        let mut obligations = Vec::new();
        let mut failed = Vec::new();
        for (field, target) in [
            ("obligation_proof_notes", &mut obligations),
            ("failed_proof_notes", &mut failed),
        ] {
            let Some(values) = evidence_object.get(field).and_then(JValue::array) else {
                findings.push(Finding::new(
                    "invalid",
                    format!("{name}: missing or malformed {field}"),
                ));
                valid = false;
                break;
            };
            for value in values {
                let Some(note) = value.string().filter(|note| !note.trim().is_empty()) else {
                    findings.push(Finding::new(
                        "invalid",
                        format!("{name}: missing or malformed {field}"),
                    ));
                    valid = false;
                    break;
                };
                target.push(note.to_string());
            }
            if !valid {
                break;
            }
        }
        if !valid {
            continue;
        }
        if name.starts_with(&format!("{}::", package.crate_name)) {
            functions.insert(
                name.clone(),
                FunctionEvidence {
                    obligation_proof_notes: obligations,
                    failed_proof_notes: failed.clone(),
                },
            );
        }
        for note in &failed {
            let category = diagnostic_category.unwrap_or("unproved");
            let message = format!("{name}: failed proof obligation note {note:?}");
            findings.push(Finding::new(category, message));
        }
    }
    functions
}

fn reported_trust_uses(audit: &SourceAudit) -> Vec<String> {
    let mut uses = audit.trust_uses.clone();
    uses.extend(audit.authorized_trusts.clone());
    uses.sort();
    uses.dedup();
    uses
}

pub fn evaluate(
    package: &VerifiedPackage,
    audit: &SourceAudit,
    parsed: Option<&JValue>,
    stdout: &str,
    stderr: &str,
) -> Evaluation {
    let mut findings = audit.findings.clone();
    for site in &audit.trust_uses {
        findings.push(Finding::new(
            "trust",
            format!("unauthorized explicit trust: {site}"),
        ));
    }
    for exclusion in &audit.exclusions {
        if !package
            .exclusions
            .iter()
            .any(|allowed| allowed == exclusion)
        {
            // Unauthorized sites already have a specific finding; keep this guard for
            // externally constructed audits.
            let message = format!("unauthorized or unresolved Verus exclusion: {exclusion}");
            if !findings.iter().any(|finding| finding.message == message) {
                findings.push(Finding::new("trust", message));
            }
        }
    }
    for declared in &package.exclusions {
        if !audit.exclusions.iter().any(|site| site == declared) {
            findings.push(Finding::new(
                "invalid",
                format!("declared exclusion `{declared}` was not found in audited source"),
            ));
        }
    }

    let stdout_diagnostics = stdout
        .lines()
        .take_while(|line| !line.trim_start().starts_with('{'))
        .collect::<Vec<_>>()
        .join("\n");
    let combined_diagnostics = format!("{stderr}\n{stdout_diagnostics}");
    let (diagnostic_category, diagnostic_message) =
        match classify_diagnostics(&combined_diagnostics) {
            Some((category, line)) => {
                findings.push(Finding::new(category, format!("Verus diagnostic: {line}")));
                (Some(category), Some(line))
            }
            None => (None, None),
        };
    let diagnostic = diagnostic_message.as_deref();

    let mut functions = BTreeMap::new();
    if let Some(doc) = parsed {
        evaluate_metadata(doc, &mut findings);
        evaluate_results(doc, &mut findings, diagnostic);
        functions = evaluate_functions(doc, package, &mut findings, diagnostic_category);
    }
    if parsed.is_none() {
        let properties = package
            .properties
            .iter()
            .map(|property| PropertyReport {
                id: property.id.clone(),
                note: property.note.clone(),
                status: "incomplete".to_string(),
                production: Vec::new(),
                proofs: Vec::new(),
                witnesses: Vec::new(),
                missing: Vec::new(),
                obligations: BTreeMap::new(),
                failed_proof_notes: BTreeMap::new(),
            })
            .collect();
        return Evaluation {
            findings,
            properties,
            verified_functions: Vec::new(),
            trust_uses: reported_trust_uses(audit),
            exclusion_sites: audit.exclusions.clone(),
        };
    }
    let report_valid = findings.is_empty();

    let mut properties = Vec::with_capacity(package.properties.len());
    for property in &package.properties {
        let mut production = Vec::new();
        let mut proofs = Vec::new();
        let mut witnesses = Vec::new();
        let mut missing_entries = Vec::new();
        let mut obligations = BTreeMap::new();
        let mut failed = BTreeMap::new();
        for (targets, present, kind) in [
            (&property.production, &mut production, "production function"),
            (&property.proofs, &mut proofs, "proof entry"),
            (&property.witnesses, &mut witnesses, "witness"),
        ] {
            for name in targets {
                let Some(evidence) = functions.get(name) else {
                    findings.push(Finding::new(
                        "missing",
                        format!("{}: {kind} missing: {name}", property.id),
                    ));
                    missing_entries.push(name.clone());
                    continue;
                };
                present.push(name.clone());
                if !evidence.failed_proof_notes.is_empty() {
                    failed.insert(name.clone(), evidence.failed_proof_notes.clone());
                }
            }
        }
        for name in &property.production {
            if let Some(evidence) = functions.get(name) {
                obligations.insert(name.clone(), evidence.obligation_proof_notes.clone());
            }
            let has_note = functions
                .get(name)
                .is_some_and(|evidence| evidence.obligation_proof_notes.contains(&property.note));
            if !has_note {
                findings.push(Finding::new(
                    "missing",
                    format!(
                        "{}: proof obligation note {:?} missing from {name}",
                        property.id, property.note
                    ),
                ));
                missing_entries.push(format!("{name}#{}", property.note));
            }
        }
        let bound = missing_entries.is_empty();
        let failed_relevant = failed.iter().any(|(name, notes)| {
            name == &property.note
                || notes.iter().any(|note| note == &property.note)
                || property.proofs.contains(name)
                || property.witnesses.contains(name)
        });
        let status = if failed_relevant {
            diagnostic_category.unwrap_or("unproved").to_string()
        } else if functions.is_empty() || diagnostic_category == Some("incomplete") {
            "incomplete".to_string()
        } else if !bound {
            "missing".to_string()
        } else if report_valid {
            "verified".to_string()
        } else {
            "incomplete".to_string()
        };
        properties.push(PropertyReport {
            id: property.id.clone(),
            note: property.note.clone(),
            status,
            production,
            proofs,
            witnesses,
            missing: missing_entries,
            obligations,
            failed_proof_notes: failed,
        });
    }
    Evaluation {
        findings,
        properties,
        verified_functions: functions.keys().cloned().collect(),
        trust_uses: reported_trust_uses(audit),
        exclusion_sites: audit.exclusions.clone(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::verify::manifest::PropertySpec;

    fn package(production: &[&str], proofs: &[&str], witnesses: &[&str]) -> VerifiedPackage {
        VerifiedPackage {
            name: "pkg".to_string(),
            version: "0.1.0".to_string(),
            crate_name: "pkg".to_string(),
            manifest_dir: std::path::PathBuf::from("/tmp/pkg"),
            features: vec!["verus".to_string()],
            properties: vec![PropertySpec {
                id: "property".to_string(),
                production: production
                    .iter()
                    .map(|value| (*value).to_string())
                    .collect(),
                proofs: proofs.iter().map(|value| (*value).to_string()).collect(),
                note: "property_note".to_string(),
                witnesses: witnesses.iter().map(|value| (*value).to_string()).collect(),
            }],
            exclusions: Vec::new(),
            external_trait_specifications: Vec::new(),
            dependencies: Vec::new(),
        }
    }

    fn valid_report_json() -> String {
        json!({
            "verus": {
                "version": VERUS_VERSION,
                "commit": VERUS_COMMIT,
                "platform": {"os": "linux", "arch": "x86_64"},
                "profile": "release",
                "toolchain": format!("{VERUS_TOOLCHAIN}-{TARGET} (overridden by environment variable RUSTUP_TOOLCHAIN)")
            },
            "verification-results": {
                "success": true,
                "errors": 0,
                "verified": 3,
                "encountered-error": false,
                "encountered-vir-error": false,
                "is-verifying-entire-crate": true
            },
            "func-details": {
                "pkg::f": {
                    "obligation_proof_notes": ["property_note"],
                    "failed_proof_notes": []
                },
                "pkg::proof": {
                    "obligation_proof_notes": [],
                    "failed_proof_notes": []
                },
                "pkg::witness": {
                    "obligation_proof_notes": [],
                    "failed_proof_notes": []
                },
                "core::external": {
                    "obligation_proof_notes": [],
                    "failed_proof_notes": []
                }
            }
        })
        .to_string()
    }

    fn evaluate_json(package: &VerifiedPackage, json_text: &str) -> Evaluation {
        let parsed = parse_root_report(json_text).expect("valid root report");
        let empty_audit = SourceAudit::default();
        evaluate(package, &empty_audit, Some(&parsed), json_text, "")
    }

    #[test]
    fn parser_rejects_duplicate_fields_and_accepts_summaries() {
        let value = parse_root_report(
            "verification results:: 2 verified, 0 errors\n{\"verus\":{},\"verus\":{}}",
        );
        assert!(value.is_err());
        let value = parse_root_report(
            "verification results:: 2 verified, 0 \
             errors\n{\"verus\":{},\"verification-results\":{},\"func-details\":{}}",
        )
        .unwrap();
        assert!(value.get("verus").is_some());
    }

    #[test]
    fn parser_rejects_error_summary() {
        let error =
            parse_root_report("verification results:: 1 verified, 1 errors\n{}").unwrap_err();
        assert!(error.contains("reported errors"));
    }

    #[test]
    fn pre_run_evaluation_does_not_report_missing_properties() {
        let package = package(&["pkg::f"], &["pkg::proof"], &[]);
        let audit = SourceAudit::default();
        let evaluation = evaluate(&package, &audit, None, "", "");
        assert!(evaluation.findings.is_empty(), "{:?}", evaluation.findings);
        assert_eq!(evaluation.properties.len(), 1);
        assert_eq!(evaluation.properties[0].status, "incomplete");
    }

    #[test]
    fn complete_report_verifies_bound_property() {
        let package = package(&["pkg::f"], &["pkg::proof"], &["pkg::witness"]);
        let evaluation = evaluate_json(&package, &valid_report_json());
        assert!(evaluation.findings.is_empty(), "{:?}", evaluation.findings);
        assert_eq!(evaluation.properties.len(), 1);
        assert_eq!(evaluation.properties[0].status, "verified");
        assert_eq!(evaluation.properties[0].witnesses, vec!["pkg::witness"]);
    }

    #[test]
    fn missing_notes_and_failed_notes_are_rejected() {
        let package = package(&["pkg::f"], &["pkg::proof"], &[]);
        let mut document: serde_json::Value = serde_json::from_str(&valid_report_json()).unwrap();
        document["func-details"]["pkg::f"]["obligation_proof_notes"] = json!([]);
        let evaluation = evaluate_json(&package, &document.to_string());
        assert!(
            evaluation
                .findings
                .iter()
                .any(|finding| finding.category == "missing")
        );
        assert_eq!(evaluation.properties[0].status, "missing");

        let mut document: serde_json::Value = serde_json::from_str(&valid_report_json()).unwrap();
        document["func-details"]["pkg::proof"]["failed_proof_notes"] = json!(["property_note"]);
        let evaluation = evaluate_json(&package, &document.to_string());
        assert!(
            evaluation
                .findings
                .iter()
                .any(|finding| finding.category == "unproved")
        );
        assert_eq!(evaluation.properties[0].status, "unproved");
    }

    #[test]
    fn wrong_toolchain_and_partial_verification_are_rejected() {
        let package = package(&["pkg::f"], &["pkg::proof"], &[]);
        let mut document: serde_json::Value = serde_json::from_str(&valid_report_json()).unwrap();
        document["verus"]["toolchain"] = json!("nightly");
        document["verification-results"]["is-verifying-entire-crate"] = json!(false);
        let evaluation = evaluate_json(&package, &document.to_string());
        assert!(
            evaluation
                .findings
                .iter()
                .any(|finding| finding.category == "invalid")
        );
        assert!(
            evaluation
                .findings
                .iter()
                .any(|finding| finding.category == "incomplete")
        );
    }

    #[test]
    fn diagnostic_categories_follow_priority_over_line_order() {
        let text = "error: assertion failed\nresource limit exceeded";
        assert_eq!(
            classify_diagnostics(text).map(|(category, _)| category),
            Some("incomplete")
        );
        let text = "error: could not compile `pkg`\nerror: postcondition not satisfied";
        assert_eq!(
            classify_diagnostics(text).map(|(category, _)| category),
            Some("counterexample")
        );
    }

    #[test]
    fn report_symbol_names_do_not_trigger_diagnostics() {
        let package = package(&["pkg::f"], &["pkg::proof"], &[]);
        let json = valid_report_json().replacen(
            "\"pkg::f\":",
            "\"pkg::unsupported_feature\": {\"obligation_proof_notes\": [], \
             \"failed_proof_notes\": []}, \"pkg::f\":",
            1,
        );
        let evaluation = evaluate_json(&package, &json);
        assert!(evaluation.findings.is_empty(), "{:?}", evaluation.findings);
        assert_eq!(evaluation.properties[0].status, "verified");
    }

    #[test]
    fn duplicate_fields_inside_root_report_are_rejected() {
        let json = valid_report_json();
        let broken = json.replacen("\"version\":", "\"version\":\"duplicate\",\"version\":", 1);
        assert!(parse_root_report(&broken).is_err());
    }

    #[test]
    fn source_audit_rejects_hidden_trust_in_macros_and_nested_items() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("src")).unwrap();
        std::fs::write(
            temp.path().join("src/lib.rs"),
            "#![verifier::trusted]\nmacro_rules! hide { () => { #[verifier::external] fn hidden() \
             {} }; }\nfn outer() { if true { #[verifier::trusted] fn nested() {} } }\n",
        )
        .unwrap();
        let mut package = package(&["pkg::f"], &["pkg::proof"], &[]);
        package.manifest_dir = temp.path().to_path_buf();
        let audit = audit_source(&package);
        assert!(
            audit
                .findings
                .iter()
                .any(|finding| finding.category == "trust"),
            "{:?}",
            audit.findings
        );
        assert!(!audit.trust_uses.is_empty(), "{:?}", audit.trust_uses);
    }

    #[test]
    fn source_audit_rejects_external_trait_specification() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("src")).unwrap();
        std::fs::write(
            temp.path().join("src/lib.rs"),
            "#[verifier::external_trait_specification]\npub trait Trusted {}\n",
        )
        .unwrap();
        let mut package = package(&["pkg::f"], &["pkg::proof"], &[]);
        package.manifest_dir = temp.path().to_path_buf();
        let audit = audit_source(&package);
        assert!(
            audit
                .findings
                .iter()
                .any(|finding| finding.category == "trust"),
            "{:?}",
            audit.findings
        );

        package.external_trait_specifications = vec!["pkg::Trusted".to_string()];
        let audit = audit_source(&package);
        assert!(audit.findings.is_empty(), "{:?}", audit.findings);
        assert!(
            audit
                .authorized_trusts
                .iter()
                .any(|entry| entry.contains("external_trait_specification")),
            "{:?}",
            audit.authorized_trusts
        );
    }

    #[test]
    fn source_audit_allows_declared_exclusion_and_rejects_trust() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("src")).unwrap();
        std::fs::write(
            temp.path().join("src/lib.rs"),
            "#[cfg_attr(feature = \"verus\", verifier::external)]\npub fn excluded() {}\n",
        )
        .unwrap();
        let mut package = package(&["pkg::f"], &["pkg::proof"], &[]);
        package.manifest_dir = temp.path().to_path_buf();
        package.exclusions = vec!["pkg::excluded".to_string()];
        let audit = audit_source(&package);
        assert!(audit.findings.is_empty(), "{:?}", audit.findings);
        assert_eq!(audit.exclusions, vec!["pkg::excluded"]);

        std::fs::write(
            temp.path().join("src/lib.rs"),
            "#[verifier::external_body]\npub fn leaked() {}\nfn trust() { assume(false); }\n",
        )
        .unwrap();
        let audit = audit_source(&package);
        assert!(
            audit
                .findings
                .iter()
                .any(|finding| finding.category == "trust")
        );
        assert!(audit.trust_uses.iter().any(|site| site.contains("assume")));
        assert!(!audit.exclusions.contains(&"pkg::excluded".to_string()));
    }

    #[test]
    fn source_audit_resolves_association_exclusion_path() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("src")).unwrap();
        std::fs::write(
            temp.path().join("src/lib.rs"),
            "pub struct Gap;\nimpl Gap {\n    #[cfg_attr(feature = \"verus\", \
             verifier::external)]\n    pub fn in_tree(&self) {}\n}\n",
        )
        .unwrap();
        let mut package = package(&["pkg::f"], &["pkg::proof"], &[]);
        package.manifest_dir = temp.path().to_path_buf();
        package.exclusions = vec!["pkg::Gap::in_tree".to_string()];
        let audit = audit_source(&package);
        assert!(audit.findings.is_empty(), "{:?}", audit.findings);
        assert_eq!(audit.exclusions, vec!["pkg::Gap::in_tree"]);
    }

    #[test]
    fn source_audit_rejects_exclusion_hidden_in_verus_macro() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("src")).unwrap();
        std::fs::write(
            temp.path().join("src/lib.rs"),
            "verus! {\n    #[verifier::external]\n    fn hidden() {}\n}\n",
        )
        .unwrap();
        let mut package = package(&["pkg::f"], &["pkg::proof"], &[]);
        package.manifest_dir = temp.path().to_path_buf();
        let audit = audit_source(&package);
        assert!(
            audit
                .findings
                .iter()
                .any(|finding| finding.category == "trust" && finding.message.contains("external")),
            "{:?}",
            audit.findings
        );
    }

    #[test]
    fn source_audit_rejects_non_function_exclusion_and_macro_boundaries() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("src/gaps")).unwrap();
        std::fs::write(
            temp.path().join("src/gaps/mod.rs"),
            "#[verifier::external]\nimpl Gap {}\n",
        )
        .unwrap();
        let mut pkg = package(&["pkg::f"], &["pkg::proof"], &[]);
        pkg.manifest_dir = temp.path().to_path_buf();
        pkg.exclusions = vec!["pkg::gaps".to_string()];
        let audit = audit_source(&pkg);
        assert!(
            audit
                .findings
                .iter()
                .any(|finding| finding.category == "trust"),
            "{:?}",
            audit.findings
        );

        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("src")).unwrap();
        std::fs::write(
            temp.path().join("src/lib.rs"),
            "macro_rules! hide_path { () => { #[path = \"../outside.rs\"] mod hidden; } }\nconst \
             X: usize = { macro_rules! hide_trust { () => { #[verifier::trusted] fn f() {} }; } 0 \
             };\n",
        )
        .unwrap();
        let mut package = package(&["pkg::f"], &["pkg::proof"], &[]);
        package.manifest_dir = temp.path().to_path_buf();
        let audit = audit_source(&package);
        assert!(
            audit
                .findings
                .iter()
                .any(|finding| finding.category == "incomplete"
                    && finding.message.contains("#[path]")),
            "{:?}",
            audit.findings
        );
        assert!(
            audit
                .findings
                .iter()
                .any(|finding| finding.category == "trust"),
            "{:?}",
            audit.findings
        );
    }

    #[test]
    fn source_audit_ignores_ordinary_external_macro_identifiers() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("src")).unwrap();
        std::fs::write(
            temp.path().join("src/lib.rs"),
            "fn f() { assert_eq!(external.entries.len(), 1); }\n",
        )
        .unwrap();
        let mut pkg = package(&["pkg::f"], &["pkg::proof"], &[]);
        pkg.manifest_dir = temp.path().to_path_buf();
        let audit = audit_source(&pkg);
        assert!(audit.findings.is_empty(), "{:?}", audit.findings);
    }

    #[test]
    fn source_audit_rejects_forwarded_macro_attributes() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("src")).unwrap();
        std::fs::write(
            temp.path().join("src/lib.rs"),
            r#"macro_rules! hide_attr { ($a:meta) => { #[$a] fn hidden() {} }; }
hide_attr!(verifier::external);
macro_rules! hide_path { ($a:meta) => { #[$a] mod hidden; }; }
hide_path!(path = "../outside.rs");
macro_rules! hide_trait { ($a:ident) => { #[verifier::$a] trait Evil {} }; }
hide_trait!(external_trait_specification);
verus_verify!(external_trait_extension);
"#,
        )
        .unwrap();
        let mut pkg = package(&["pkg::f"], &["pkg::proof"], &[]);
        pkg.manifest_dir = temp.path().to_path_buf();
        let audit = audit_source(&pkg);
        assert!(
            audit
                .findings
                .iter()
                .any(|finding| finding.category == "trust"),
            "{:?}",
            audit.findings
        );
        assert!(
            audit
                .findings
                .iter()
                .any(|finding| finding.category == "incomplete"
                    && finding.message.contains("#[path] forwarded")),
            "{:?}",
            audit.findings
        );
        assert!(
            audit
                .findings
                .iter()
                .any(|finding| finding.message.contains("external_trait_specification")),
            "{:?}",
            audit.findings
        );
        assert!(
            audit
                .findings
                .iter()
                .any(|finding| finding.message.contains("external_trait_extension")),
            "{:?}",
            audit.findings
        );
    }

    #[test]
    fn source_audit_rejects_path_override_and_include() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("src")).unwrap();
        std::fs::write(
            temp.path().join("src/lib.rs"),
            "#[path = \"other.rs\"]\nmod other;\nfn f() { include!(\"x.rs\"); }\n",
        )
        .unwrap();
        let mut package = package(&["pkg::f"], &["pkg::proof"], &[]);
        package.manifest_dir = temp.path().to_path_buf();
        let audit = audit_source(&package);
        assert!(
            audit
                .findings
                .iter()
                .any(|finding| finding.message.contains("#[path]"))
        );
        assert!(
            audit
                .findings
                .iter()
                .any(|finding| finding.message.contains("include!"))
        );
    }
}
