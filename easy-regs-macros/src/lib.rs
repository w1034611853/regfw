//! Proc macros of the register framework.
//!
//! - [`#[easy_regs]`](easy_regs) gives the bilge bitfield structs of a module
//!   field accessors on their register views;
//! - [`#[register_error]`](register_error) makes SNAFU errors name the line
//!   they were built on.
//!
//! Both reference the framework as `::register_framework`. Pass
//! `framework = path` when it is embedded under another path.
//!
//! ```
//! use bilge::prelude::*;
//! use easy_regs_macros::easy_regs;
//! use register_framework::{reg_dump, RegDesc, RegisterMap};
//!
//! #[easy_regs]
//! pub mod regs {
//!     use bilge::prelude::*;
//!
//!     /// Command register.
//!     #[bitsize(32)]
//!     #[derive(FromBits, DebugBits, Clone, Copy)]
//!     pub struct Control {
//!         pub start: bool,
//!         pub queue: u4,
//!         reserved: u27,
//!     }
//! }
//!
//! use regs::ControlEasyRegExt;
//!
//! let mut map = RegisterMap::<()>::new(0x100, "DEV").unwrap();
//! let control = map.create_reg::<regs::Control, 0>(RegDesc::new("CONTROL", 0, 32), None).unwrap();
//! map.finish().unwrap();
//! control.set_start(true).set_queue(u4::new(5));
//! assert!((control.start(), control.queue()) == (true, u4::new(5)));
//! // Reserved fields have neither accessors nor dump entries.
//! assert_eq!(reg_dump!(&control).to_string(), "  DEV.CONTROL = 0x0000000b {start=1, queue=0x5}\n");
//! ```

use proc_macro::TokenStream;
use proc_macro2::TokenStream as Tokens;
use quote::{format_ident, quote, ToTokens};
use syn::parse::{Parse, ParseStream};
use syn::punctuated::Punctuated;
use syn::{
    parse_macro_input, parse_quote, Attribute, Error, Expr, Fields, Ident, Item, ItemMod, ItemStruct, Lit, LitStr,
    Meta, MetaList, Path, Result, Token, Type,
};

/// Options of both macros: where to find the framework.
struct FrameworkArgs {
    framework: Path,
}

impl Parse for FrameworkArgs {
    fn parse(input: ParseStream<'_>) -> Result<Self> {
        let mut args = Self {
            framework: parse_quote!(::register_framework),
        };
        while !input.is_empty() {
            let key: Ident = input.parse()?;
            input.parse::<Token![=]>()?;
            if key != "framework" {
                return Err(Error::new(
                    key.span(),
                    format_args!("unknown {key} option; supported: framework = path"),
                ));
            }
            args.framework = input.parse()?;
            if input.peek(Token![,]) {
                input.parse::<Token![,]>()?;
            } else if !input.is_empty() {
                return Err(input.error("expected `,` between options"));
            }
        }
        Ok(args)
    }
}

// ---------------------------------------------------------------------------
// #[easy_regs]
// ---------------------------------------------------------------------------

/// Generates, for every `#[bitsize(N)]` struct of an inline module:
///
/// - inherent `raw()` and `from_raw()`;
/// - its [`RegDumpFields`](register_framework::RegDumpFields) implementation,
///   one entry per field;
/// - a `RegisterEasyRegExt` trait for
///   [`RegView<Register>`](register_framework::RegView): a getter, a setter
///   and, for unsigned fields, wrapping `inc`, `inc_by`, `dec` and `dec_by`.
///
/// Setters store through the view: no MMIO access and no callback runs.
/// Reserved and padding fields get no accessor, and `#[easy(skip)]` hides a
/// field the same way. The module's `easy_regs_prelude` exports the extension
/// traits.
#[proc_macro_attribute]
pub fn easy_regs(args: TokenStream, input: TokenStream) -> TokenStream {
    let args = parse_macro_input!(args as FrameworkArgs);
    let mut module = parse_macro_input!(input as ItemMod);
    match expand_easy_regs(&args.framework, &mut module) {
        Ok(()) => quote!(#module).into(),
        Err(error) => error.into_compile_error().into(),
    }
}

fn expand_easy_regs(framework: &Path, module: &mut ItemMod) -> Result<()> {
    let items = &mut module
        .content
        .as_mut()
        .ok_or_else(|| {
            Error::new_spanned(
                &module.ident,
                "#[easy_regs] requires an inline module: `pub mod name { ... }`",
            )
        })?
        .1;
    let registers: Vec<&ItemStruct> = items
        .iter()
        .filter_map(|item| match item {
            Item::Struct(item_struct) if item_struct.attrs.iter().any(|attr| attr.path().is_ident("bitsize")) => {
                Some(item_struct)
            }
            _ => None,
        })
        .collect();
    if registers.is_empty() {
        return Err(Error::new_spanned(
            &module.ident,
            "#[easy_regs] found no `#[bitsize(...)]` struct in this module",
        ));
    }
    let mut generated: Vec<Item> = Vec::new();
    let mut extensions = Vec::new();
    for register in &registers {
        let cfg: Vec<Attribute> = register.attrs.iter().filter(|attr| attr.path().is_ident("cfg")).cloned().collect();
        let mut items = register_items(register, framework)?;
        for item in &mut items {
            let attrs = match item {
                Item::Impl(item) => &mut item.attrs,
                Item::Trait(item) => &mut item.attrs,
                _ => continue,
            };
            attrs.extend(cfg.clone());
        }
        generated.extend(items);
        extensions.push((format_ident!("{}EasyRegExt", register.ident), cfg));
    }
    let exports = extensions.iter().map(|(extension, cfg)| quote!(#(#cfg)* pub use super::#extension;));
    generated.push(parse_quote! {
        /// The extension traits of the registers of this module.
        pub mod easy_regs_prelude {
            #(#exports)*
        }
    });
    // `#[easy(..)]` is consumed here; it must not reach rustc or bilge.
    for item in items.iter_mut() {
        if let Item::Struct(item_struct) = item {
            if let Fields::Named(fields) = &mut item_struct.fields {
                for field in &mut fields.named {
                    field.attrs.retain(|attr| !attr.path().is_ident("easy"));
                }
            }
        }
    }
    items.extend(generated);
    Ok(())
}

/// The items one register gets.
fn register_items(register: &ItemStruct, framework: &Path) -> Result<Vec<Item>> {
    let Fields::Named(fields) = &register.fields else {
        return Err(Error::new_spanned(
            register,
            "#[easy_regs] only supports bitfield structs with named fields",
        ));
    };
    let name = &register.ident;
    // Signature and body of every accessor.
    let mut methods: Vec<(Tokens, Tokens)> = Vec::new();
    let mut dumps = Vec::new();
    let (mut reserved, mut padding) = (0, 0);
    for field in &fields.named {
        let (getter, ty) = (field.ident.as_ref().expect("named field"), &field.ty);
        // bilge numbers the reserved and padding fields of a struct.
        let numbered = match getter.to_string().as_str() {
            "reserved" | "_reserved" => {
                reserved += 1;
                Some(format_ident!("reserved_{}", "i".repeat(reserved), span = getter.span()))
            }
            "padding" | "_padding" => {
                padding += 1;
                Some(format_ident!("padding_{}", "i".repeat(padding), span = getter.span()))
            }
            _ => None,
        };
        let text = getter.to_string();
        if numbered.is_some()
            || text.starts_with("reserved")
            || text.contains("reserved_")
            || text.contains("padding_")
            || easy_skip(&field.attrs)?
        {
            continue;
        }
        dumps.push(dump_field(getter, ty, framework));
        methods.extend(accessors(getter, ty, name, framework));
    }
    let signatures = methods.iter().map(|(signature, _)| quote!(#signature;));
    let bodies = methods
        .iter()
        .map(|(signature, body)| quote! { #[inline] #signature { #body } });
    let count = dumps.len();
    let extension = format_ident!("{}EasyRegExt", name);
    Ok(vec![
        parse_quote! {
            impl #name {
                /// The register as the raw value of its bitfield width.
                #[inline]
                pub fn raw(self) -> <Self as #framework::RegisterValue>::Raw {
                    #framework::RegisterValue::into_raw(self)
                }

                /// The register from a raw value of its bitfield width.
                #[inline]
                pub fn from_raw(raw: <Self as #framework::RegisterValue>::Raw) -> Self {
                    #framework::RegisterValue::from_raw(raw)
                }
            }
        },
        parse_quote! {
            impl #framework::RegDumpFields for #name {
                #[inline]
                fn reg_dump_fields(self) -> Vec<#framework::RegDumpField> {
                    let mut __fields = Vec::with_capacity(#count);
                    #(#dumps)*
                    __fields
                }
            }
        },
        parse_quote! {
            /// Field accessors of `#name` on its register view.
            pub trait #extension {
                #(#signatures)*
            }
        },
        parse_quote! {
            impl<Ctx, const RANK: usize> #extension for #framework::RegView<#name, Ctx, RANK> {
                #(#bodies)*
            }
        },
    ])
}

/// The accessors of one field: getter, setter and, for an unsigned field,
/// the wrapping `inc`, `inc_by`, `dec` and `dec_by`.
fn accessors(getter: &Ident, ty: &Type, name: &Ident, framework: &Path) -> Vec<(Tokens, Tokens)> {
    let setter = format_ident!("set_{}", getter);
    // Stores the register as `edit` leaves it.
    let store = |edit: Tokens| {
        quote! {{
            self.modify(|raw| {
                let mut register = <#name as #framework::RegisterValue>::from_raw(*raw);
                #edit
                *raw = <#name as #framework::RegisterValue>::into_raw(register);
            });
            self
        }}
    };
    let mut methods = vec![
        (quote!(fn #getter(&self) -> #ty), quote!(self.read().#getter())),
        (
            quote!(fn #setter(&self, value: #ty) -> &Self),
            store(quote!(register.#setter(value);)),
        ),
    ];
    let Some(width) = unsigned_width(ty) else {
        return methods;
    };
    // A `uN` field keeps the next wider primitive; the value wraps masked to
    // N bits, so `new` never sees an out-of-range value.
    let underlying = match width {
        1..=8 => quote!(u8),
        9..=16 => quote!(u16),
        17..=32 => quote!(u32),
        _ => quote!(u64),
    };
    let operations = [("inc", quote!(wrapping_add)), ("dec", quote!(wrapping_sub))];
    for (suffix, operation) in &operations {
        for by in [false, true] {
            // `n` is the operand of the `_by` forms.
            let (method, step, value) = if by {
                (format_ident!("{}_{suffix}_by", getter), quote!(n), quote!(n.value()))
            } else {
                (format_ident!("{}_{suffix}", getter), quote!(1), quote!(1))
            };
            let next = if matches!(width, 8 | 16 | 32 | 64) {
                quote!(old.#operation(#step))
            } else {
                quote!(<#ty>::new(old.value().#operation(#value) & ((1u64 << #width) - 1) as #underlying))
            };
            let argument = by.then(|| quote!(n: #ty));
            let signature = match &argument {
                Some(argument) => quote!(fn #method(&self, #argument) -> &Self),
                None => quote!(fn #method(&self) -> &Self),
            };
            let edit = quote!(let old = register.#getter(); register.#setter(#next););
            methods.push((signature, store(edit)));
        }
    }
    methods
}

/// Statement that appends one field of the value to `__fields`. bilge's
/// common field types become integers; any other type is dumped as text.
fn dump_field(getter: &Ident, ty: &Type, framework: &Path) -> Tokens {
    let text = || quote!(__fields.push(#framework::RegDumpField::debug(stringify!(#getter), format!("{:?}", self.#getter()))););
    let Some(ident) = last_segment(ty) else {
        return text();
    };
    let ident = ident.to_string();
    if ident == "bool" {
        return quote!(__fields.push(#framework::RegDumpField::boolean(stringify!(#getter), self.#getter())););
    }
    match unsigned_width(ty) {
        Some(width @ (8 | 16 | 32 | 64)) => {
            quote!(__fields.push(#framework::RegDumpField::unsigned(stringify!(#getter), self.#getter() as u64, #width as u8));)
        }
        // `uN` holds its value in `.value()`.
        Some(width) => {
            quote!(__fields.push(#framework::RegDumpField::unsigned(stringify!(#getter), self.#getter().value() as u64, #width as u8));)
        }
        None => text(),
    }
}

fn last_segment(ty: &Type) -> Option<&Ident> {
    match ty {
        Type::Path(path) if path.qself.is_none() => path.path.segments.last().map(|segment| &segment.ident),
        _ => None,
    }
}

/// Bit width of a field typed as an unsigned integer, primitive or `uN`.
fn unsigned_width(ty: &Type) -> Option<u16> {
    let ident = last_segment(ty)?.to_string();
    let width = ident.strip_prefix('u')?.parse().ok()?;
    (1..=64).contains(&width).then_some(width)
}

/// `#[easy(skip)]` on a field. Any other `easy` option is an error.
fn easy_skip(attrs: &[Attribute]) -> Result<bool> {
    attrs
        .iter()
        .filter(|attr| attr.path().is_ident("easy"))
        .try_fold(false, |_, attr| {
            attr.parse_nested_meta(|meta| {
                if meta.path.is_ident("skip") {
                    Ok(())
                } else {
                    Err(meta.error("supported easy field option: skip"))
                }
            })
            .map(|()| true)
        })
}

// ---------------------------------------------------------------------------
// #[register_error]
// ---------------------------------------------------------------------------

/// Makes every logical layer of a `#[derive(Snafu)]` error report where it
/// was built. It works with the derive instead of replacing it: each
/// non-`transparent` variant or struct gets a hidden field
///
/// ```text
/// #[snafu(implicit)]
/// __rf_location: ::register_framework::snafu::Location
/// ```
///
/// and the format of its `snafu(display(...))` ends with `"\n  at {__rf_location}"`.
/// The derive also gets `snafu(crate_root(::register_framework::snafu))`, so a
/// device crate needs no second SNAFU dependency. The attribute has to stand
/// above the derive for that.
///
/// ```
/// use register_framework::{register_error, snafu::prelude::*};
///
/// #[register_error]
/// #[derive(Debug, Snafu)]
/// enum Error {
///     #[snafu(display("queue {queue} is full"))]
///     QueueFull { queue: u32 },
///     #[snafu(display("unknown register"))]
///     Unknown,
/// }
///
/// let error = QueueFullSnafu { queue: 3u32 }.build();
/// assert!(error.to_string().starts_with("queue 3 is full\n  at "));
/// let error = UnknownSnafu.build();
/// assert!(error.to_string().starts_with("unknown register\n  at "));
/// ```
#[proc_macro_attribute]
pub fn register_error(args: TokenStream, input: TokenStream) -> TokenStream {
    let args = parse_macro_input!(args as FrameworkArgs);
    let mut item = parse_macro_input!(input as Item);
    let framework = &args.framework;
    let result = match &mut item {
        Item::Enum(item) => {
            let root = ensure_snafu_root(&mut item.attrs, framework);
            root.and_then(|()| {
                item.variants.iter_mut().try_for_each(|variant| {
                    expand_layer(&mut variant.attrs, &mut variant.fields, &variant.ident, framework)
                })
            })
        }
        Item::Struct(item) => {
            let root = ensure_snafu_root(&mut item.attrs, framework);
            root.and_then(|()| expand_layer(&mut item.attrs, &mut item.fields, &item.ident, framework))
        }
        other => Err(Error::new_spanned(
            other,
            "#[register_error] supports only error enums or structs",
        )),
    };
    match result {
        Ok(()) => quote!(#item).into(),
        Err(error) => error.into_compile_error().into(),
    }
}

/// One error layer: the hidden location field, then its display format.
fn expand_layer(attrs: &mut Vec<Attribute>, fields: &mut Fields, owner: &Ident, framework: &Path) -> Result<()> {
    if snafu_metas(attrs)?.any(|meta| meta.path().is_ident("transparent")) {
        return Ok(());
    }
    let location = quote!(#framework::snafu::Location);
    match fields {
        Fields::Named(named) => {
            if named
                .named
                .iter()
                .any(|field| field.ident.as_ref().is_some_and(|ident| ident == "__rf_location"))
            {
                return Err(Error::new_spanned(
                    owner,
                    "#[register_error] reserves the field name `__rf_location`",
                ));
            }
            named
                .named
                .push(parse_quote!(#[snafu(implicit)] __rf_location: #location));
        }
        Fields::Unit => *fields = Fields::Named(parse_quote!({ #[snafu(implicit)] __rf_location: #location })),
        Fields::Unnamed(_) => {
            return Err(Error::new_spanned(
                owner,
                "#[register_error] does not inject fields into tuple variants or structs; use named fields, \
                 or mark a pure wrapper #[snafu(transparent)]",
            ));
        }
    }
    append_location_to_display(attrs, owner)
}

/// Adds `crate_root` to the `snafu` attribute unless the layer sets one.
fn ensure_snafu_root(attrs: &mut Vec<Attribute>, framework: &Path) -> Result<()> {
    if snafu_metas(attrs)?.any(|meta| meta.path().is_ident("crate_root")) {
        return Ok(());
    }
    attrs.push(parse_quote!(#[snafu(crate_root(#framework::snafu))]));
    Ok(())
}

/// The options of every `#[snafu(...)]` attribute.
fn snafu_metas(attrs: &[Attribute]) -> Result<impl Iterator<Item = Meta> + '_> {
    let metas = attrs
        .iter()
        .filter(|attr| attr.path().is_ident("snafu"))
        .filter_map(|attr| match &attr.meta {
            Meta::List(list) => Some(list),
            _ => None,
        })
        .map(|list| list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated))
        .collect::<Result<Vec<_>>>()?;
    Ok(metas.into_iter().flatten())
}

/// Appends the location to the first `snafu(display(...))` of the layer, or
/// adds a display named after the layer when there is none.
fn append_location_to_display(attrs: &mut Vec<Attribute>, owner: &Ident) -> Result<()> {
    let mut found = false;
    for attr in attrs.iter_mut().filter(|attr| attr.path().is_ident("snafu")) {
        let Meta::List(snafu) = &mut attr.meta else {
            continue;
        };
        let mut metas: Punctuated<Meta, Token![,]> = snafu.parse_args_with(Punctuated::parse_terminated)?;
        let mut changed = false;
        for meta in &mut metas {
            let Meta::List(display) = meta else {
                continue;
            };
            if !display.path.is_ident("display") {
                continue;
            }
            if found {
                return Err(Error::new_spanned(
                    owner,
                    "#[register_error] found more than one snafu(display(...)) on the same error layer",
                ));
            }
            locate_display(display)?;
            found = true;
            changed = true;
        }
        if changed {
            snafu.tokens = metas.to_token_stream();
        }
    }
    if !found {
        let format = LitStr::new(&format!("{}\n  at {{__rf_location}}", owner), owner.span());
        attrs.push(parse_quote!(#[snafu(display(#format))]));
    }
    Ok(())
}

/// Ends the format string of one `snafu(display(...))` with the location.
fn locate_display(display: &mut MetaList) -> Result<()> {
    let literal = "snafu(display(...)) must start with a string literal for #[register_error]";
    let mut args: Punctuated<Expr, Token![,]> = display.parse_args_with(Punctuated::parse_terminated)?;
    let Some(first) = args.first_mut() else {
        return Err(Error::new_spanned(&*display, literal));
    };
    let Expr::Lit(expr) = &mut *first else {
        return Err(Error::new_spanned(&*first, literal));
    };
    let Lit::Str(lit) = &mut expr.lit else {
        return Err(Error::new_spanned(&expr.lit, literal));
    };
    let value = lit.value();
    if !value.contains("{__rf_location}") {
        *lit = LitStr::new(&(value + "\n  at {__rf_location}"), lit.span());
    }
    display.tokens = args.to_token_stream();
    Ok(())
}
