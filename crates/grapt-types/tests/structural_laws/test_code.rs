//! What counts as test code: an item gated by a `#[cfg]` predicate that
//! only holds under test, or a test-harness function. Production code is
//! the file with those items removed. Testkit code is production code whose
//! `#[cfg]` holds only under test or a feature no shipped build enables; the
//! other laws still read it, and only test weight counts it as test.

use std::collections::BTreeSet;

use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::visit_mut::{self, VisitMut};
use syn::{Attribute, ImplItem, Item, Meta, Stmt, Token, TraitItem};

/// Test-harness attributes in use; any other attribute ending in `test`
/// could be a pass-through macro and must not hide production code.
const HARNESS: [&[&str]; 2] = [&["test"], &["tokio", "test"]];

/// A `#[cfg]` predicate that can only hold when compiling tests, or a
/// test-harness attribute. `#[cfg(any(test, feature = ".."))]` is
/// production: a feature can ship it.
pub(crate) fn is_test_only(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        let path: Vec<String> = attr
            .path()
            .segments
            .iter()
            .map(|s| s.ident.to_string())
            .collect();
        if HARNESS
            .iter()
            .any(|harness| path.iter().map(String::as_str).eq(harness.iter().copied()))
        {
            return true;
        }
        attr.path().is_ident("cfg")
            && attr
                .parse_args::<Meta>()
                .is_ok_and(|predicate| requires_test(&predicate))
    })
}

fn requires_test(predicate: &Meta) -> bool {
    requires(predicate, &BTreeSet::new())
}

/// A `#[cfg]` on these attributes holds only under test or one of
/// `unshipped`, the features no shipped build enables.
pub(crate) fn is_testkit(attrs: &[Attribute], unshipped: &BTreeSet<String>) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("cfg")
            && attr
                .parse_args::<Meta>()
                .is_ok_and(|predicate| requires(&predicate, unshipped))
    })
}

/// Whether `predicate` can only hold under test or an `unshipped` feature.
fn requires(predicate: &Meta, unshipped: &BTreeSet<String>) -> bool {
    match predicate {
        Meta::Path(path) => path.is_ident("test"),
        Meta::List(list) => {
            let Ok(args) = list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            else {
                return false;
            };
            if list.path.is_ident("all") {
                args.iter().any(|arg| requires(arg, unshipped))
            } else if list.path.is_ident("any") {
                !args.is_empty() && args.iter().all(|arg| requires(arg, unshipped))
            } else {
                false
            }
        }
        Meta::NameValue(pair) => {
            pair.path.is_ident("feature")
                && matches!(
                    &pair.value,
                    syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(name), .. })
                        if unshipped.contains(&name.value())
                )
        }
    }
}

/// Line ranges of the production items `unshipped` features gate.
pub(crate) fn testkit_ranges(ast: &syn::File, unshipped: &BTreeSet<String>) -> Vec<(usize, usize)> {
    let mut found = Testkit {
        unshipped,
        ranges: Vec::new(),
    };
    syn::visit::Visit::visit_file(&mut found, ast);
    found.ranges
}

struct Testkit<'a> {
    unshipped: &'a BTreeSet<String>,
    ranges: Vec<(usize, usize)>,
}

impl Testkit<'_> {
    /// Record `node` when gated; `true` when its inside needs no visit.
    fn gated<T: Spanned>(&mut self, node: &T, attrs: &[Attribute]) -> bool {
        if is_testkit(attrs, self.unshipped) {
            let span = node.span();
            self.ranges.push((span.start().line, span.end().line));
            true
        } else {
            false
        }
    }
}

impl<'ast> syn::visit::Visit<'ast> for Testkit<'_> {
    fn visit_item(&mut self, item: &'ast Item) {
        if !self.gated(item, item_attrs(item)) {
            syn::visit::visit_item(self, item);
        }
    }

    fn visit_impl_item(&mut self, item: &'ast ImplItem) {
        if !self.gated(item, impl_item_attrs(item)) {
            syn::visit::visit_impl_item(self, item);
        }
    }

    fn visit_trait_item(&mut self, item: &'ast TraitItem) {
        if !self.gated(item, trait_item_attrs(item)) {
            syn::visit::visit_trait_item(self, item);
        }
    }

    fn visit_stmt(&mut self, stmt: &'ast Stmt) {
        if let Stmt::Local(local) = stmt {
            if self.gated(local, &local.attrs) {
                return;
            }
        }
        syn::visit::visit_stmt(self, stmt);
    }

    fn visit_field(&mut self, field: &'ast syn::Field) {
        if !self.gated(field, &field.attrs) {
            syn::visit::visit_field(self, field);
        }
    }

    fn visit_variant(&mut self, variant: &'ast syn::Variant) {
        if !self.gated(variant, &variant.attrs) {
            syn::visit::visit_variant(self, variant);
        }
    }

    fn visit_arm(&mut self, arm: &'ast syn::Arm) {
        if !self.gated(arm, &arm.attrs) {
            syn::visit::visit_arm(self, arm);
        }
    }
}

/// The production view of `ast`, and the line ranges of what was removed.
pub(crate) fn strip(ast: &mut syn::File) -> Vec<(usize, usize)> {
    let mut strip = StripTests::default();
    strip.visit_file_mut(ast);
    strip.ranges
}

/// Removes test-only items, recording the line range each one spanned.
#[derive(Default)]
struct StripTests {
    ranges: Vec<(usize, usize)>,
}

impl StripTests {
    fn keep<T: Spanned>(&mut self, node: &T, attrs: &[Attribute]) -> bool {
        if is_test_only(attrs) {
            let span = node.span();
            self.ranges.push((span.start().line, span.end().line));
            false
        } else {
            true
        }
    }
}

impl VisitMut for StripTests {
    fn visit_file_mut(&mut self, file: &mut syn::File) {
        file.items.retain(|item| self.keep(item, item_attrs(item)));
        visit_mut::visit_file_mut(self, file);
    }

    fn visit_item_mod_mut(&mut self, module: &mut syn::ItemMod) {
        if let Some((_, items)) = &mut module.content {
            items.retain(|item| self.keep(item, item_attrs(item)));
        }
        visit_mut::visit_item_mod_mut(self, module);
    }

    fn visit_item_impl_mut(&mut self, block: &mut syn::ItemImpl) {
        block
            .items
            .retain(|item| self.keep(item, impl_item_attrs(item)));
        visit_mut::visit_item_impl_mut(self, block);
    }

    fn visit_item_trait_mut(&mut self, block: &mut syn::ItemTrait) {
        block
            .items
            .retain(|item| self.keep(item, trait_item_attrs(item)));
        visit_mut::visit_item_trait_mut(self, block);
    }

    fn visit_block_mut(&mut self, block: &mut syn::Block) {
        block.stmts.retain(|stmt| match stmt {
            Stmt::Item(item) => self.keep(item, item_attrs(item)),
            Stmt::Local(local) => self.keep(local, &local.attrs),
            _ => true,
        });
        visit_mut::visit_block_mut(self, block);
    }
}

pub(crate) fn item_attrs(item: &Item) -> &[Attribute] {
    match item {
        Item::Const(i) => &i.attrs,
        Item::Enum(i) => &i.attrs,
        Item::ExternCrate(i) => &i.attrs,
        Item::Fn(i) => &i.attrs,
        Item::ForeignMod(i) => &i.attrs,
        Item::Impl(i) => &i.attrs,
        Item::Macro(i) => &i.attrs,
        Item::Mod(i) => &i.attrs,
        Item::Static(i) => &i.attrs,
        Item::Struct(i) => &i.attrs,
        Item::Trait(i) => &i.attrs,
        Item::TraitAlias(i) => &i.attrs,
        Item::Type(i) => &i.attrs,
        Item::Union(i) => &i.attrs,
        Item::Use(i) => &i.attrs,
        _ => &[],
    }
}

fn impl_item_attrs(item: &ImplItem) -> &[Attribute] {
    match item {
        ImplItem::Const(i) => &i.attrs,
        ImplItem::Fn(i) => &i.attrs,
        ImplItem::Type(i) => &i.attrs,
        ImplItem::Macro(i) => &i.attrs,
        _ => &[],
    }
}

fn trait_item_attrs(item: &TraitItem) -> &[Attribute] {
    match item {
        TraitItem::Const(i) => &i.attrs,
        TraitItem::Fn(i) => &i.attrs,
        TraitItem::Type(i) => &i.attrs,
        TraitItem::Macro(i) => &i.attrs,
        _ => &[],
    }
}
