//! Source boundary auditing for Verus trust attributes, exclusions, and macros.

use std::{collections::BTreeSet, path::Path, str::FromStr};

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use syn::{Attribute, ImplItem, Item, Meta, TraitItem, visit::Visit};

use super::{evaluation::Finding, manifest::VerifiedPackage};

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

#[cfg(test)]
mod tests {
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
