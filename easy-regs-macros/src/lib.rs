//! `#[easy_regs]`：为一个内联模块中的 bilge bitfield 寄存器批量生成
//! `register_framework::TypedReg<T, Ctx>` 字段级 backdoor getter/setter。
//!
//! 默认框架路径是 `::register_framework`：
//!
//! ```ignore
//! #[easy_regs]
//! pub mod regs { ... }
//! ```
//!
//! 若 `reg_map.rs` 作为当前 crate 的模块使用：
//!
//! ```ignore
//! #[easy_regs(framework = crate::reg_map)]
//! pub mod regs { ... }
//! ```

use proc_macro::TokenStream;
use quote::{format_ident, quote, ToTokens};
use syn::parse::{Parse, ParseStream, Parser};
use syn::{
    parse_macro_input, punctuated::Punctuated, Attribute, Error, Expr, Fields, Ident, Item, ItemEnum,
    ItemMod, ItemStruct, Lit, Meta, Path, Result, Token, Type, Variant,
};

struct EasyRegsArgs {
    framework: Path,
}

impl Default for EasyRegsArgs {
    fn default() -> Self {
        Self {
            framework: syn::parse_quote!(::register_framework),
        }
    }
}

impl Parse for EasyRegsArgs {
    fn parse(input: ParseStream<'_>) -> Result<Self> {
        if input.is_empty() {
            return Ok(Self::default());
        }

        let mut args = Self::default();
        while !input.is_empty() {
            let key: Ident = input.parse()?;
            input.parse::<Token![=]>()?;
            match key.to_string().as_str() {
                "framework" => {
                    args.framework = input.parse()?;
                }
                _ => {
                    return Err(Error::new(
                        key.span(),
                        "unknown easy_regs option; supported: framework = path",
                    ));
                }
            }

            if input.peek(Token![,]) {
                input.parse::<Token![,]>()?;
            } else if !input.is_empty() {
                return Err(input.error("expected `,` between easy_regs options"));
            }
        }
        Ok(args)
    }
}

#[proc_macro_attribute]
pub fn easy_regs(args: TokenStream, input: TokenStream) -> TokenStream {
    let args = parse_macro_input!(args as EasyRegsArgs);
    let mut module = parse_macro_input!(input as ItemMod);

    match expand_easy_regs(&args, &mut module) {
        Ok(()) => quote!(#module).into(),
        Err(error) => error.into_compile_error().into(),
    }
}

fn expand_easy_regs(args: &EasyRegsArgs, module: &mut ItemMod) -> Result<()> {
    let (_, items) = module.content.as_mut().ok_or_else(|| {
        Error::new_spanned(
            &module.ident,
            "#[easy_regs] requires an inline module: `pub mod name { ... }`",
        )
    })?;

    let register_structs: Vec<ItemStruct> = items
        .iter()
        .filter_map(|item| match item {
            Item::Struct(item_struct) if has_bitsize(&item_struct.attrs) => {
                Some(item_struct.clone())
            }
            _ => None,
        })
        .collect();

    // `#[easy(skip)]` is consumed by this macro and must not be forwarded to rustc/bilge.
    for item in items.iter_mut() {
        if let Item::Struct(item_struct) = item {
            if let Fields::Named(fields) = &mut item_struct.fields {
                for field in &mut fields.named {
                    field.attrs.retain(|attr| !attr.path().is_ident("easy"));
                }
            }
        }
    }

    if register_structs.is_empty() {
        return Err(Error::new_spanned(
            &module.ident,
            "#[easy_regs] found no `#[bitsize(...)]` structs in this module",
        ));
    }

    let framework = &args.framework;
    let mut generated_items = Vec::<Item>::new();
    let mut extension_traits = Vec::<Ident>::new();

    for register in &register_structs {
        let generated = generate_register_extension(register, framework)?;
        extension_traits.push(format_ident!("{}EasyRegExt", register.ident));
        let file: syn::File = syn::parse2(generated)?;
        generated_items.extend(file.items);
    }

    let prelude = quote! {
        /// `#[easy_regs]` 为本模块生成的字段访问扩展 trait。
        pub mod easy_regs_prelude {
            #(pub use super::#extension_traits;)*
        }
    };
    let prelude_file: syn::File = syn::parse2(prelude)?;
    generated_items.extend(prelude_file.items);
    items.extend(generated_items);
    Ok(())
}

fn has_bitsize(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| attr.path().is_ident("bitsize"))
}

fn generate_register_extension(register: &ItemStruct, framework: &Path) -> Result<proc_macro2::TokenStream> {
    let register_ident = &register.ident;
    let trait_ident = format_ident!("{}EasyRegExt", register_ident);

    let Fields::Named(fields) = &register.fields else {
        return Err(Error::new_spanned(
            register,
            "#[easy_regs] only supports bitfield structs with named fields",
        ));
    };

    let mut trait_methods = Vec::new();
    let mut impl_methods = Vec::new();
    let mut dump_field_pushes = Vec::new();
    let mut reserved_count = 0;
    let mut padding_count = 0;

    for field in &fields.named {
        let field_ident = field.ident.as_ref().expect("named field");
        let field_ty = &field.ty;
        let name = field_ident.to_string();
        // bilge 0.2 numbers anonymous reserved and padding fields before
        // it generates their getter-only accessors.
        let special_getter = match name.as_str() {
            "reserved" | "_reserved" => {
                reserved_count += 1;
                Some(format_ident!("reserved_{}", "i".repeat(reserved_count), span = field_ident.span()))
            }
            "padding" | "_padding" => {
                padding_count += 1;
                Some(format_ident!("padding_{}", "i".repeat(padding_count), span = field_ident.span()))
            }
            _ => None,
        };

        // RegDump diagnostics include every hardware field, including reserved fields.
        // The getter/setter convenience API may still skip reserved/easy(skip) fields.
        let dump_getter = special_getter.as_ref().unwrap_or(field_ident);
        dump_field_pushes.push(generate_dump_field(dump_getter, field_ty, framework));

        if special_getter.is_some() || name.starts_with("reserved")
            || name.contains("reserved_") || name.contains("padding_")
            || has_easy_skip(&field.attrs)
        {
            continue;
        }

        let getter_ident = field_ident;
        let setter_ident = format_ident!("set_{}", field_ident);

        trait_methods.push(quote! {
            fn #getter_ident(&self) -> #field_ty;
        });
        impl_methods.push(quote! {
            #[inline]
            fn #getter_ident(&self) -> #field_ty {
                self.read().#getter_ident()
            }
        });

        // v8.10: keep the declared bilge field type visible at the API boundary.
        // No integer auto-conversion/truncation is performed by easy_regs.
        // For an arbitrary-width field such as `u12`, callers must pass a
        // real `u12` (typically `value.u12()` from register-framework).
        trait_methods.push(quote! {
            fn #setter_ident(&self, value: #field_ty) -> &Self;
        });
        impl_methods.push(quote! {
            #[inline]
            fn #setter_ident(&self, value: #field_ty) -> &Self {
                self.backdoor_modify(|register| {
                    register.#setter_ident(value);
                })
            }
        });

        // Hardware-internal arithmetic is meaningful only for unsigned numeric
        // fields. `unsigned_width()` recognizes primitive u8/u16/u32/u64 and
        // bilge arbitrary-width uN aliases, while bool/enum/custom fields are
        // deliberately left with getter/setter only.
        let Some(field_width) = unsigned_field_width(field_ty) else {
            continue;
        };

        let inc_ident = format_ident!("{}_inc", field_ident);
        let inc_by_ident = format_ident!("{}_inc_by", field_ident);
        let dec_ident = format_ident!("{}_dec", field_ident);
        let dec_by_ident = format_ident!("{}_dec_by", field_ident);

        trait_methods.push(quote! {
            fn #inc_ident(&self) -> &Self;
            fn #inc_by_ident(&self, n: #field_ty) -> &Self;
            fn #dec_ident(&self) -> &Self;
            fn #dec_by_ident(&self, n: #field_ty) -> &Self;
        });

        let (inc_value, inc_by_value, dec_value, dec_by_value) =
            generate_wrapping_field_values(field_ty, field_width);

        impl_methods.push(quote! {
            #[inline]
            fn #inc_ident(&self) -> &Self {
                self.backdoor_modify(|register| {
                    let old = register.#getter_ident();
                    register.#setter_ident(#inc_value);
                })
            }

            #[inline]
            fn #inc_by_ident(&self, n: #field_ty) -> &Self {
                self.backdoor_modify(|register| {
                    let old = register.#getter_ident();
                    register.#setter_ident(#inc_by_value);
                })
            }

            #[inline]
            fn #dec_ident(&self) -> &Self {
                self.backdoor_modify(|register| {
                    let old = register.#getter_ident();
                    register.#setter_ident(#dec_value);
                })
            }

            #[inline]
            fn #dec_by_ident(&self, n: #field_ty) -> &Self {
                self.backdoor_modify(|register| {
                    let old = register.#getter_ident();
                    register.#setter_ident(#dec_by_value);
                })
            }
        });
    }

    Ok(quote! {
        impl #register_ident {
            /// 返回与 `#[bitsize]` 声明宽度一致的 raw 值。
            #[inline]
            pub fn raw(self) -> <Self as #framework::RegisterValue>::Raw {
                #framework::RegisterValue::raw(self)
            }

            /// 从与 `#[bitsize]` 声明宽度一致的 raw 值构造寄存器强类型。
            #[inline]
            pub fn from_raw(raw: <Self as #framework::RegisterValue>::Raw) -> Self {
                <Self as #framework::RegisterValue>::from_raw(raw)
            }
        }

        impl #framework::RegDumpFields for #register_ident {
            #[inline]
            fn reg_dump_fields(self) -> Vec<#framework::RegDumpField> {
                let mut __fields = Vec::new();
                #(#dump_field_pushes)*
                __fields
            }
        }

        pub trait #trait_ident {
            #(#trait_methods)*
        }

        impl<__Ctx, __Index> #trait_ident
            for #framework::TypedReg<#register_ident, __Ctx, __Index>
        where
            __Index: #framework::RegIndexShape,
        {
            #(#impl_methods)*
        }
    })
}

/// Generate one framework-native RegDump field extraction statement.
///
/// bilge's common field types are recognized syntactically so diagnostic values
/// can be normalized to integer hardware notation. Unknown/custom field types
/// fall back to `Debug` without affecting normal register access APIs.
fn generate_dump_field(
    field_ident: &Ident,
    field_ty: &Type,
    framework: &Path,
) -> proc_macro2::TokenStream {
    let Some(type_ident) = simple_type_ident(field_ty) else {
        return quote! {
            __fields.push(#framework::RegDumpField::debug(
                stringify!(#field_ident),
                format!("{:?}", self.#field_ident()),
            ));
        };
    };

    let type_name = type_ident.to_string();
    if type_name == "bool" {
        return quote! {
            __fields.push(#framework::RegDumpField::boolean(
                stringify!(#field_ident),
                self.#field_ident(),
            ));
        };
    }

    if let Some(width) = unsigned_width(&type_name) {
        let width_lit = width as u8;
        if matches!(width, 8 | 16 | 32 | 64) {
            return quote! {
                __fields.push(#framework::RegDumpField::unsigned(
                    stringify!(#field_ident),
                    self.#field_ident() as u64,
                    #width_lit,
                ));
            };
        }

        // bilge arbitrary_int uN values expose `.value()`.
        return quote! {
            __fields.push(#framework::RegDumpField::unsigned(
                stringify!(#field_ident),
                self.#field_ident().value() as u64,
                #width_lit,
            ));
        };
    }

    quote! {
        __fields.push(#framework::RegDumpField::debug(
            stringify!(#field_ident),
            format!("{:?}", self.#field_ident()),
        ));
    }
}

fn simple_type_ident(ty: &Type) -> Option<&Ident> {
    let Type::Path(path) = ty else {
        return None;
    };
    if path.qself.is_some() {
        return None;
    }
    path.path.segments.last().map(|segment| &segment.ident)
}

/// Return the bit width for fields that support generated wrapping arithmetic.
///
/// This deliberately accepts only syntactic unsigned integer field types. It
/// therefore excludes bool, bilge enums and custom field types without adding
/// trait bounds that could break otherwise valid `#[easy_regs]` definitions.
fn unsigned_field_width(ty: &Type) -> Option<u16> {
    simple_type_ident(ty).and_then(|ident| unsigned_width(&ident.to_string()))
}

/// Generate the four value expressions used by field inc/dec methods.
///
/// Native unsigned fields use their inherent wrapping operations. Non-native
/// bilge `uN` fields wrap the underlying primitive value, mask it to exactly N
/// bits, and only then reconstruct `uN`; therefore `new()` never receives an
/// out-of-range value and cannot panic on arithmetic overflow.
fn generate_wrapping_field_values(
    field_ty: &Type,
    width: u16,
) -> (
    proc_macro2::TokenStream,
    proc_macro2::TokenStream,
    proc_macro2::TokenStream,
    proc_macro2::TokenStream,
) {
    if matches!(width, 8 | 16 | 32 | 64) {
        return (
            quote!(old.wrapping_add(1)),
            quote!(old.wrapping_add(n)),
            quote!(old.wrapping_sub(1)),
            quote!(old.wrapping_sub(n)),
        );
    }

    // arbitrary-int/bilge represents uN with the next fitting primitive type.
    let underlying_ty = match width {
        1..=7 => quote!(u8),
        9..=15 => quote!(u16),
        17..=31 => quote!(u32),
        33..=63 => quote!(u64),
        _ => unreachable!("unsigned_width only accepts field widths 1..=64"),
    };
    let mask = ((1u128 << width) - 1) as u64;

    (
        quote!(<#field_ty>::new(
            old.value().wrapping_add(1) & (#mask as #underlying_ty)
        )),
        quote!(<#field_ty>::new(
            old.value().wrapping_add(n.value()) & (#mask as #underlying_ty)
        )),
        quote!(<#field_ty>::new(
            old.value().wrapping_sub(1) & (#mask as #underlying_ty)
        )),
        quote!(<#field_ty>::new(
            old.value().wrapping_sub(n.value()) & (#mask as #underlying_ty)
        )),
    )
}

fn unsigned_width(name: &str) -> Option<u16> {
    let digits = name.strip_prefix('u')?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let width: u16 = digits.parse().ok()?;
    (1..=64).contains(&width).then_some(width)
}

fn has_easy_skip(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        if !attr.path().is_ident("easy") {
            return false;
        }
        let mut skip = false;
        let _ = attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("skip") {
                skip = true;
                Ok(())
            } else {
                Err(meta.error("supported easy field option: skip"))
            }
        });
        skip
    })
}



// -----------------------------------------------------------------------------
// #[register_error] — v8.16 SNAFU located-error helper
// -----------------------------------------------------------------------------

/// Options accepted by [`register_error`].
///
/// The default framework path is `::register_framework`, matching `#[easy_regs]`.
/// Use `#[register_error(framework = crate)]` only when embedding the framework
/// source directly into another crate.
struct RegisterErrorArgs {
    framework: Path,
}

impl Default for RegisterErrorArgs {
    fn default() -> Self {
        Self {
            framework: syn::parse_quote!(::register_framework),
        }
    }
}

impl Parse for RegisterErrorArgs {
    fn parse(input: ParseStream<'_>) -> Result<Self> {
        if input.is_empty() {
            return Ok(Self::default());
        }

        let mut args = Self::default();
        while !input.is_empty() {
            let key: Ident = input.parse()?;
            input.parse::<Token![=]>()?;
            match key.to_string().as_str() {
                "framework" => args.framework = input.parse()?,
                _ => {
                    return Err(Error::new(
                        key.span(),
                        "unknown register_error option; supported: framework = path",
                    ));
                }
            }

            if input.peek(Token![,]) {
                input.parse::<Token![,]>()?;
            } else if !input.is_empty() {
                return Err(input.error("expected `,` between register_error options"));
            }
        }
        Ok(args)
    }
}
/// Make every logical SNAFU error layer automatically carry and display its
/// source-code location.
///
/// This macro intentionally works *with* `#[derive(Snafu)]` instead of replacing
/// SNAFU. For every non-`transparent` enum variant (or named/unit error struct)
/// it injects:
///
/// ```ignore
/// #[snafu(implicit)]
/// __rf_location: ::register_framework::snafu::Location
/// ```
///
/// and appends `"\\n  at {__rf_location}"` to the SNAFU display format.
/// `transparent` variants are left untouched because they are not a distinct
/// logical frame in the error chain.
///
/// The macro also injects `#[snafu(crate_root(::register_framework::snafu))]`,
/// so downstream device crates only need `register-framework`; they do not need
/// a second direct SNAFU dependency just to satisfy generated derive paths.
#[proc_macro_attribute]
pub fn register_error(args: TokenStream, input: TokenStream) -> TokenStream {
    let args = parse_macro_input!(args as RegisterErrorArgs);
    let mut item = parse_macro_input!(input as Item);

    let result = match &mut item {
        Item::Enum(item_enum) => expand_register_error_enum(&args, item_enum),
        Item::Struct(item_struct) => expand_register_error_struct(&args, item_struct),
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

fn expand_register_error_enum(args: &RegisterErrorArgs, item: &mut ItemEnum) -> Result<()> {
    ensure_snafu_crate_root(&mut item.attrs, &args.framework)?;
    for variant in &mut item.variants {
        expand_register_error_variant(args, variant)?;
    }
    Ok(())
}

fn expand_register_error_struct(args: &RegisterErrorArgs, item: &mut ItemStruct) -> Result<()> {
    ensure_snafu_crate_root(&mut item.attrs, &args.framework)?;

    if has_snafu_flag(&item.attrs, "transparent")? {
        return Ok(());
    }

    inject_location_field(&mut item.fields, &args.framework, &item.ident)?;
    append_location_to_display(&mut item.attrs, &item.ident)?;
    Ok(())
}

fn expand_register_error_variant(args: &RegisterErrorArgs, variant: &mut Variant) -> Result<()> {
    if has_snafu_flag(&variant.attrs, "transparent")? {
        return Ok(());
    }

    inject_location_field(&mut variant.fields, &args.framework, &variant.ident)?;
    append_location_to_display(&mut variant.attrs, &variant.ident)?;
    Ok(())
}

fn inject_location_field(fields: &mut Fields, framework: &Path, owner: &Ident) -> Result<()> {
    let field: syn::Field = syn::Field::parse_named.parse2(quote! {
        #[snafu(implicit)]
        __rf_location: #framework::snafu::Location
    })?;

    match fields {
        Fields::Named(named) => {
            if named.named.iter().any(|field| {
                field.ident.as_ref().is_some_and(|ident| ident == "__rf_location")
            }) {
                return Err(Error::new_spanned(
                    owner,
                    "#[register_error] reserves the field name `__rf_location`",
                ));
            }
            named.named.push(field);
        }
        Fields::Unit => {
            let mut named = Punctuated::new();
            named.push(field);
            *fields = Fields::Named(syn::FieldsNamed {
                brace_token: syn::token::Brace::default(),
                named,
            });
        }
        Fields::Unnamed(_) => {
            return Err(Error::new_spanned(
                owner,
                "#[register_error] does not inject fields into tuple variants/structs; convert this error layer to named fields, or mark a pure wrapper #[snafu(transparent)]",
            ));
        }
    }

    Ok(())
}

fn ensure_snafu_crate_root(attrs: &mut Vec<Attribute>, framework: &Path) -> Result<()> {
    for attr in attrs.iter() {
        if !attr.path().is_ident("snafu") {
            continue;
        }
        let Meta::List(list) = &attr.meta else {
            continue;
        };
        let metas: Punctuated<Meta, Token![,]> =
            list.parse_args_with(Punctuated::parse_terminated)?;
        if metas.iter().any(|meta| meta.path().is_ident("crate_root")) {
            return Ok(());
        }
    }

    attrs.push(syn::parse_quote!(
        #[snafu(crate_root(#framework::snafu))]
    ));
    Ok(())
}

fn has_snafu_flag(attrs: &[Attribute], name: &str) -> Result<bool> {
    for attr in attrs {
        if !attr.path().is_ident("snafu") {
            continue;
        }
        let Meta::List(list) = &attr.meta else {
            continue;
        };
        let metas: Punctuated<Meta, Token![,]> =
            list.parse_args_with(Punctuated::parse_terminated)?;
        if metas.iter().any(|meta| meta.path().is_ident(name)) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Append the hidden location field to the first `snafu(display(...))` format
/// string. If the layer has no explicit display, create a stable default using
/// the variant/struct name plus location.
fn append_location_to_display(attrs: &mut Vec<Attribute>, owner: &Ident) -> Result<()> {
    let mut found = false;

    for attr in attrs.iter_mut() {
        if !attr.path().is_ident("snafu") {
            continue;
        }

        let Meta::List(snafu_list) = &mut attr.meta else {
            continue;
        };
        let mut metas: Punctuated<Meta, Token![,]> =
            snafu_list.parse_args_with(Punctuated::parse_terminated)?;
        let mut changed = false;

        for meta in metas.iter_mut() {
            let Meta::List(display_list) = meta else {
                continue;
            };
            if !display_list.path.is_ident("display") {
                continue;
            }
            if found {
                return Err(Error::new_spanned(
                    owner,
                    "#[register_error] found more than one snafu(display(...)) on the same error layer",
                ));
            }

            let mut args: Punctuated<Expr, Token![,]> =
                display_list.parse_args_with(Punctuated::parse_terminated)?;
            let Some(first) = args.first_mut() else {
                return Err(Error::new_spanned(
                    &*display_list,
                    "snafu(display(...)) must start with a string literal for #[register_error]",
                ));
            };

            let Expr::Lit(expr_lit) = first else {
                return Err(Error::new_spanned(
                    first,
                    "#[register_error] requires the first snafu(display(...)) argument to be a string literal",
                ));
            };
            let Lit::Str(lit) = &mut expr_lit.lit else {
                return Err(Error::new_spanned(
                    &expr_lit.lit,
                    "#[register_error] requires the first snafu(display(...)) argument to be a string literal",
                ));
            };

            let suffix = "\n  at {__rf_location}";
            let value = lit.value();
            if !value.contains("{__rf_location}") {
                *lit = syn::LitStr::new(&(value + suffix), lit.span());
            }
            display_list.tokens = args.to_token_stream();
            found = true;
            changed = true;
        }

        if changed {
            snafu_list.tokens = metas.to_token_stream();
        }
    }

    if !found {
        let default = syn::LitStr::new(
            &format!("{}\n  at {{__rf_location}}", owner),
            owner.span(),
        );
        attrs.push(syn::parse_quote!(
            #[snafu(display(#default))]
        ));
    }

    Ok(())
}
