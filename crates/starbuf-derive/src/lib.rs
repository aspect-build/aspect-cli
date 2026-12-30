extern crate proc_macro;

use std::collections::BTreeMap;

use anyhow::{Error, bail};
use darling::{FromField, FromMeta, FromVariant};
use proc_macro2::{Span, TokenStream};
use quote::{ToTokens, quote};
use syn::Item;
use syn::parse::Parser;
use syn::{Attribute, Field, ItemStruct, Lit, Meta, parse_str, spanned::Spanned};
use syn::{
    Data, DataEnum, DataStruct, DeriveInput, Fields, FieldsNamed, FieldsUnnamed, Ident, Type,
    Variant,
};

#[derive(FromField, FromVariant, Debug, Default)]
#[darling(attributes(prost))]
#[allow(dead_code)]
struct ProstAttrs {
    #[darling(default)]
    optional: bool,
    #[darling(default)]
    required: bool,
    #[darling(default)]
    repeated: bool,
    #[darling(default)]
    packed: bool,

    #[darling(default)]
    message: bool,
    #[darling(default)]
    uint32: bool,
    #[darling(default)]
    int32: bool,
    #[darling(default)]
    uint64: bool,
    #[darling(default)]
    int64: bool,
    #[darling(default)]
    bool: bool,
    #[darling(default)]
    string: bool,

    oneof: Option<String>,
    enumeration: Option<String>,
    map: Option<String>,
    tags: Option<String>,
    tag: Option<String>,
    default: Option<String>,
    bytes: Option<darling::util::Override<syn::Path>>,
}

#[derive(FromField, FromVariant, Debug, Default)]
#[darling(attributes(starbuf))]
struct StarbufAttrs {
    #[darling(default)]
    skip: bool,
    #[darling(default)]
    timestamp: bool,
    #[darling(default)]
    duration: bool,
    #[darling(default)]
    any: bool,

    #[allow(unused)]
    path: String,

    rename: Option<String>,
    return_type: Option<String>,
    return_expr: Option<String>,
}

impl From<syn::Ident> for ProstAttrs {
    fn from(_ident: syn::Ident) -> Self {
        ProstAttrs::default()
    }
}

fn try_types(input: TokenStream) -> Result<TokenStream, Error> {
    let input: Item = syn::parse2(input)?;

    fn traverse(
        prefix: TokenStream,
        defs: &mut BTreeMap<String, (Vec<TokenStream>, Vec<TokenStream>)>,
        item: &Item,
    ) {
        match item {
            Item::Mod(r#mod) if r#mod.content.is_some() => {
                let content = r#mod.content.as_ref().unwrap();
                for subitem in &content.1 {
                    let ident = &r#mod.ident;
                    let subpath = if prefix.is_empty() {
                        quote! { #ident }
                    } else {
                        quote! {#prefix::#ident}
                    };
                    let subpaths = subpath.to_string();

                    if let Item::Mod(smod) = subitem {
                        let subident = &smod.ident;
                        let subpath = quote! {#subpath::#subident};
                        let sub_key = subpath.to_string();
                        let subgenerator_fn = Ident::new(
                            &format!("{}_toplevels", sub_key.replace("::", "_").replace(" ", "")),
                            Span::call_site(),
                        );
                        let subidentstr = subident.to_string();
                        defs.entry(subpaths)
                            .or_insert_with(|| (vec![], vec![]))
                            .1
                            .push(quote! { globals.namespace(#subidentstr, #subgenerator_fn); });
                        // Ensure the sub-module entry exists even if it has no processable items
                        defs.entry(sub_key).or_insert_with(|| (vec![], vec![]));
                    }

                    traverse(subpath, defs, &subitem)
                }
            }
            Item::Enum(en) => {
                // A Rust `enum` here is either a proto *enumeration* (derives
                // `Enumeration`) or a proto *oneof* (derives `Oneof`). Only
                // enumerations get a `<Enum>Members` namespace ZST (emitted by
                // `try_enumeration`); expose it under the enum's own name so
                // `<pkg>.<mod>.<Enum>.<MEMBER>` resolves to a typed instance.
                // Oneofs register nothing (their value is surfaced via the
                // owning message's field).
                let is_enumeration = en.attrs.iter().any(|a| {
                    a.path().is_ident("derive")
                        && a.to_token_stream().to_string().contains("Enumeration")
                });
                if is_enumeration {
                    let ident = &en.ident;
                    let members_ident = Ident::new(&format!("{}Members", ident), ident.span());
                    defs.entry(prefix.to_string())
                        .or_insert_with(|| (vec![], vec![]))
                        .0
                        .push(quote! {
                            const #ident: #prefix::#members_ident = #prefix::#members_ident;
                        });
                } else {
                    defs.entry(prefix.to_string())
                        .or_insert_with(|| (vec![], vec![]))
                        .0
                        .push(quote! {});
                }
            }
            Item::Struct(st) if st.generics.params.is_empty() => {
                let ident = &st.ident;
                let subpaths = prefix.to_string();
                defs.entry(subpaths.clone())
                    .or_insert_with(|| (vec![], vec![]))
                    .0
                    .push(quote! {
                        const #ident: ::starlark::values::starlark_value_as_type::StarlarkValueAsType<#prefix::#ident> =
                        starlark::values::starlark_value_as_type::StarlarkValueAsType::new();
                    });
                let ident_snake = snake(ident.to_string());
                let constructor_fn =
                    Ident::new(&format!("{}_constructor", ident_snake), ident.span());
                defs.entry(subpaths.clone())
                    .or_insert_with(|| (vec![], vec![]))
                    .1
                    .push(quote! {
                        #prefix::#constructor_fn(globals);
                    });
                defs.entry(subpaths)
                    .or_insert_with(|| (vec![], vec![]))
                    .1
                    .push(quote! {
                        ::starbuf_types::any_registry::register(
                            <#prefix::#ident as ::prost::Name>::full_name(),
                            Box::new(|bytes: &[u8]| -> ::anyhow::Result<Box<dyn ::starbuf_types::any_registry::AnyAllocatable>> {
                                let msg = <#prefix::#ident as ::prost::Message>::decode(bytes)?;
                                Ok(Box::new(msg))
                            }),
                        );
                    });
            }
            _ => {}
        };
    }

    let mut defs: BTreeMap<String, (Vec<TokenStream>, Vec<TokenStream>)> = BTreeMap::new();

    traverse(TokenStream::new(), &mut defs, &input);

    let registers = defs.iter().map(|(k, (defs, inherit))| {
        let ident_types = Ident::new(
            &format!("{}_types", k.replace("::", "_").replace(" ", "")),
            Span::call_site(),
        );

        let ident = Ident::new(
            &format!(
                "{}_toplevels",
                k.to_string().replace("::", "_").replace(" ", "")
            ),
            Span::call_site(),
        );

        quote! {
            #[::starlark::starlark_module]
            fn #ident_types(globals: &mut ::starlark::environment::GlobalsBuilder) {
                 #(#defs)*
            }
            pub fn #ident(globals: &mut ::starlark::environment::GlobalsBuilder) {
                 #ident_types(globals);
                #(#inherit)*
            }
        }
    });

    let expanded = quote! {

        #(#registers)*

        #input
    };

    Ok(expanded)
}

struct ServiceRpc {
    name: Ident,
    method: Ident,
    request: Type,
    response: Type,
    /// Server-streaming RPC: the call returns an iterable stream handle.
    streaming: bool,
    /// Client-streaming RPC: the call takes a list of request messages.
    request_streaming: bool,
}

fn parse_service_attr(attr: TokenStream) -> Result<(Type, Vec<ServiceRpc>), Error> {
    let args: syn::punctuated::Punctuated<Meta, syn::Token![,]> =
        syn::punctuated::Punctuated::parse_terminated.parse2(attr)?;

    let mut client: Option<Type> = None;
    let mut methods: Vec<ServiceRpc> = Vec::new();

    for arg in args {
        match arg {
            Meta::NameValue(nv) if nv.path.is_ident("client") => {
                let syn::Expr::Lit(expr_lit) = &nv.value else {
                    bail!("client must be a string literal type path");
                };
                let Lit::Str(lit) = &expr_lit.lit else {
                    bail!("client must be a string literal type path");
                };
                let ty: Type = parse_str(&lit.value())?;
                client = Some(ty);
            }
            Meta::List(list) if list.path.is_ident("methods") => {
                let mut name: Option<Ident> = None;
                let mut method: Option<Ident> = None;
                let mut request: Option<Type> = None;
                let mut response: Option<Type> = None;
                let mut streaming: bool = false;
                let mut request_streaming: bool = false;

                let nested: syn::punctuated::Punctuated<Meta, syn::Token![,]> =
                    syn::punctuated::Punctuated::parse_terminated.parse2(list.tokens.clone())?;

                for nested_meta in nested.iter() {
                    match nested_meta {
                        Meta::NameValue(nv) if nv.path.is_ident("name") => {
                            let syn::Expr::Lit(expr_lit) = &nv.value else {
                                bail!("method name must be a string literal");
                            };
                            let Lit::Str(lit) = &expr_lit.lit else {
                                bail!("method name must be a string literal");
                            };
                            name = Some(Ident::new(&lit.value(), lit.span()));
                        }
                        Meta::NameValue(nv) if nv.path.is_ident("method") => {
                            let syn::Expr::Lit(expr_lit) = &nv.value else {
                                bail!("tonic method must be a string literal");
                            };
                            let Lit::Str(lit) = &expr_lit.lit else {
                                bail!("tonic method must be a string literal");
                            };
                            method = Some(Ident::new(&lit.value(), lit.span()));
                        }
                        Meta::NameValue(nv) if nv.path.is_ident("request") => {
                            let syn::Expr::Lit(expr_lit) = &nv.value else {
                                bail!("request must be a string literal type path");
                            };
                            let Lit::Str(lit) = &expr_lit.lit else {
                                bail!("request must be a string literal type path");
                            };
                            request = Some(parse_str(&lit.value())?);
                        }
                        Meta::NameValue(nv) if nv.path.is_ident("response") => {
                            let syn::Expr::Lit(expr_lit) = &nv.value else {
                                bail!("response must be a string literal type path");
                            };
                            let Lit::Str(lit) = &expr_lit.lit else {
                                bail!("response must be a string literal type path");
                            };
                            response = Some(parse_str(&lit.value())?);
                        }
                        Meta::NameValue(nv) if nv.path.is_ident("streaming") => {
                            let syn::Expr::Lit(expr_lit) = &nv.value else {
                                bail!("streaming must be a bool literal");
                            };
                            let Lit::Bool(lit) = &expr_lit.lit else {
                                bail!("streaming must be a bool literal");
                            };
                            streaming = lit.value;
                        }
                        Meta::NameValue(nv) if nv.path.is_ident("request_streaming") => {
                            let syn::Expr::Lit(expr_lit) = &nv.value else {
                                bail!("request_streaming must be a bool literal");
                            };
                            let Lit::Bool(lit) = &expr_lit.lit else {
                                bail!("request_streaming must be a bool literal");
                            };
                            request_streaming = lit.value;
                        }
                        _ => {}
                    }
                }
                let Some(name) = name else {
                    bail!("each methods(...) entry must include name");
                };
                let Some(method) = method else {
                    bail!("each methods(...) entry must include method");
                };
                let Some(request) = request else {
                    bail!("each methods(...) entry must include request");
                };
                let Some(response) = response else {
                    bail!("each methods(...) entry must include response");
                };

                if streaming && request_streaming {
                    bail!(
                        "service: bidirectional streaming is not supported (method {})",
                        name
                    );
                }

                methods.push(ServiceRpc {
                    name,
                    method,
                    request,
                    response,
                    streaming,
                    request_streaming,
                });
            }
            _ => {}
        }
    }

    let client = client
        .ok_or_else(|| anyhow::anyhow!("service attribute requires client = \"path::Type\""))?;
    if methods.is_empty() {
        bail!("service attribute requires at least one methods(...) entry");
    }

    Ok((client, methods))
}

#[proc_macro_attribute]
pub fn types(
    _attr: proc_macro::TokenStream,
    input: proc_macro::TokenStream,
) -> proc_macro::TokenStream {
    try_types(input.into()).unwrap().into()
}

fn try_message(input: TokenStream) -> Result<TokenStream, Error> {
    let input: DeriveInput = syn::parse2(input)?;
    let ident = input.ident;

    let variant_data = match input.data {
        Data::Struct(variant_data) => variant_data,
        Data::Enum(..) => bail!("message can not be derived for an enum"),
        Data::Union(..) => bail!("message can not be derived for a union"),
    };

    let (_, fields) = match variant_data {
        DataStruct {
            fields: Fields::Named(FieldsNamed { named: fields, .. }),
            ..
        } => (true, fields.into_iter().collect()),
        DataStruct {
            fields:
                Fields::Unnamed(FieldsUnnamed {
                    unnamed: fields, ..
                }),
            ..
        } => (false, fields.into_iter().collect()),
        DataStruct {
            fields: Fields::Unit,
            ..
        } => (false, Vec::new()),
    };

    let fields: Vec<(&Field, StarbufAttrs, ProstAttrs, Vec<Attribute>)> = fields
        .iter()
        .map(|f| {
            let mut doc_attrs = Vec::new();

            // Iterate through the input struct's attributes to find doc comments
            for attr in &f.attrs {
                // Check if the attribute path is "doc"
                if attr.path().is_ident("doc") {
                    // Extract the string literal from the `#[doc = "value"]` attribute
                    if let syn::Meta::NameValue(nv) = &attr.meta {
                        if let syn::Expr::Lit(expr_lit) = &nv.value {
                            if let syn::Lit::Str(lit_str) = &expr_lit.lit {
                                let doc_value = lit_str.value();
                                // Format each line as a `///` comment
                                let new_doc_attr = Attribute {
                                    pound_token: syn::token::Pound::default(),
                                    style: syn::AttrStyle::Outer,
                                    bracket_token: syn::token::Bracket::default(),
                                    meta: syn::Meta::NameValue(syn::MetaNameValue {
                                        path: syn::Path::from(syn::Ident::new("doc", attr.span())),
                                        eq_token: syn::token::Eq::default(),
                                        value: syn::Expr::Lit(syn::ExprLit {
                                            attrs: Vec::new(),
                                            lit: syn::Lit::Str(syn::LitStr::new(
                                                &doc_value,
                                                lit_str.span(),
                                            )),
                                        }),
                                    }),
                                };
                                doc_attrs.push(new_doc_attr);
                            }
                        }
                    }
                }
            }

            (
                f,
                StarbufAttrs::from_field(f).expect("failed to parse"),
                ProstAttrs::from_field(f).expect("failed to parse prost attributes"),
                doc_attrs,
            )
        })
        .collect();

    // Compute once: do any fields have Rust's #[deprecated] attribute (prost adds this for
    // proto fields with [deprecated = true]).  We use this to suppress the resulting
    // compiler warnings in the generated impls that must still access those fields.
    let struct_deprecated_allow: TokenStream = if fields
        .iter()
        .any(|(f, _, _, _)| f.attrs.iter().any(|a| a.path().is_ident("deprecated")))
    {
        quote! { #[allow(deprecated)] }
    } else {
        quote! {}
    };

    let starlark_attributes = fields.iter().map(|(field, sattrs, attrs, docs)| {
        if sattrs.skip {
            return quote! {};
        }
        let deprecated_allow = if field.attrs.iter().any(|v| v.path().is_ident("deprecated")) {
            quote! { #[allow(deprecated)] }
        } else {
            quote! {}
        };
        let new_return_type = if let Type::Path(p) = &field.ty {
            let tys = p
                .path
                .segments
                .iter()
                .map(|i| i.ident.to_string())
                .collect::<Vec<String>>()
                .join("::");

            let args = &p.path.segments.last().unwrap().arguments;
            if tys == "core::option::Option" {
                let ty: Type = parse_str(
                    format!(
                        "::starlark::values::none::NoneOr{}",
                        args.to_token_stream().to_string()
                    )
                    .as_str(),
                )
                .unwrap();
                Some(ty)
            } else if tys == "prost::alloc::vec::Vec" {
                let ty: Type = parse_str(
                    format!(
                        "::starlark::values::list::AllocList<{}>",
                        p.to_token_stream().to_string()
                    )
                    .as_str(),
                )
                .unwrap();
                Some(ty)
            } else if tys == "std::collections::HashMap" {
                let ty: Type = parse_str(
                    format!(
                        "::starlark::values::dict::AllocDict<{}>",
                        p.to_token_stream().to_string()
                    )
                    .as_str(),
                )
                .unwrap();
                Some(ty)
            } else {
                None
            }
        } else {
            None
        };

        // A duration reads as its whole milliseconds, `<field>_ms`: AXL has no
        // duration type, and a whole millisecond count is what showing or
        // comparing a time needs.
        if sattrs.duration && !attrs.repeated && !sattrs.skip {
            let fident = field.ident.clone().unwrap();
            let name = Ident::new(&format!("{fident}_ms"), Span::call_site());
            let doc = format!(" `{fident}` in whole milliseconds; None when unset.");
            return quote! {
                #[doc = #doc]
                #[starlark(attribute)]
                #deprecated_allow
                fn #name<'v>(this: ::starlark::values::Value<'v>) -> ::anyhow::Result<::starlark::values::none::NoneOr<i64>> {
                    use ::starlark::values::ValueLike;
                    use ::starlark::StarlarkResultExt;
                    #deprecated_allow
                    let this = this.downcast_ref_err::<#ident>().into_anyhow_result()?;
                    Ok(::starlark::values::none::NoneOr::from_option(
                        this.#fident.as_ref().map(|d| d.seconds * 1000 + i64::from(d.nanos) / 1_000_000),
                    ))
                }
            };
        }

        if sattrs.duration
            || sattrs.timestamp
            || sattrs.skip
            || (attrs.bytes.is_some() && attrs.repeated)
        {
            return quote! {};
        }

        // Handle Any fields: read-only, returning SBAny or NoneOr<SBAny> or AllocList<Vec<SBAny>>
        if sattrs.any {
            let fident = if sattrs.rename.is_some() {
                Ident::from_string(sattrs.rename.as_ref().unwrap()).unwrap()
            } else {
                field.ident.clone().unwrap()
            };

            let (return_type, return_expr) = if attrs.optional {
                (
                    quote! { ::starlark::values::none::NoneOr<::starbuf_types::SBAny> },
                    quote! { Ok(::starlark::values::none::NoneOr::from_option(this.#fident.as_ref().map(::starbuf_types::SBAny::from_prost))) },
                )
            } else if attrs.repeated {
                (
                    quote! { ::starlark::values::list::AllocList<Vec<::starbuf_types::SBAny>> },
                    quote! { Ok(::starlark::values::list::AllocList(this.#fident.iter().map(::starbuf_types::SBAny::from_prost).collect())) },
                )
            } else {
                (
                    quote! { ::starbuf_types::SBAny },
                    quote! { Ok(::starbuf_types::SBAny::from_prost(&this.#fident)) },
                )
            };

            return quote! {
                #(#docs)*
                #[starlark(attribute)]
                #deprecated_allow
                fn #fident<'v>(this: ::starlark::values::Value<'v>) -> ::anyhow::Result<#return_type> {
                    use ::starlark::values::ValueLike;
                    use ::starlark::StarlarkResultExt;
                    #deprecated_allow
                    let this = this.downcast_ref_err::<#ident>().into_anyhow_result()?;
                    #return_expr
                }
            };
        }

        let id_ty: Option<Type> = sattrs.return_type.as_ref().map(|ty| parse_str(ty).unwrap());

        let fident = if sattrs.rename.is_some() {
            Ident::from_string(sattrs.rename.as_ref().unwrap()).unwrap()
        } else {
            field.ident.clone().unwrap()
        };

        let return_type = if sattrs.return_type.is_some() {
            &id_ty.unwrap()
        } else if attrs.optional {
            &new_return_type.unwrap()
        } else if attrs.repeated {
            &new_return_type.unwrap()
        } else if attrs.map.is_some() {
            &new_return_type.unwrap()
        } else if attrs.oneof.is_some() {
            &new_return_type.unwrap()
        } else if attrs.enumeration.is_some() {
            // Reads return the lowercase proto name (e.g. "sha256") — the same
            // string the field has always read back as, so `== "sha256"`
            // comparisons keep working. The typed enum value is used only on
            // the write side (members + constructor); a custom value can't be
            // `==` a builtin string reliably (starlark's operand-dispatch is
            // unspecified), so reads stay string for back-compat. A value the
            // vendored proto does not know (a newer Bazel's) reads as its
            // number, so reading it never fails.
            &parse_str::<Type>("::std::string::String").expect("failed to parse String type")
        } else if attrs.bytes.is_some() {
            &parse_str::<Type>("::starlark::values::bytes::StarlarkBytes")
                .expect("failed to parse bytes type")
        } else {
            &field.ty
        };

        let return_expr = if sattrs.return_expr.is_some() {
            let expr: TokenStream =
                syn::parse_str(sattrs.return_expr.as_ref().unwrap().as_str()).unwrap();
            quote! { Ok(#expr) }
        } else if attrs.optional {
            quote! { Ok(::starlark::values::none::NoneOr::from_option(this.#fident.clone())) }
        } else if attrs.repeated {
            quote! { Ok(::starlark::values::list::AllocList(this.#fident.clone())) }
        } else if attrs.oneof.is_some() {
            quote! { Ok(::starlark::values::none::NoneOr::from_option(this.#fident.clone())) }
        } else if attrs.map.is_some() {
            quote! { Ok(::starlark::values::dict::AllocDict(this.#fident.clone())) }
        } else if attrs.enumeration.is_some() {
            let ty = Type::from_string(&attrs.enumeration.as_ref().unwrap())
                .expect("failed to parse enum type");
            quote! { Ok(#ty::try_from(this.#fident).map(|e| e.starlark_str().to_string()).unwrap_or_else(|_| this.#fident.to_string())) }
        } else if attrs.bytes.is_some() {
            quote! { Ok(::starlark::values::bytes::StarlarkBytes::new(this.#fident.as_ref())) }
        } else {
            quote! { Ok(this.#fident.clone()) }
        };

        quote! {
            #(#docs)*
            #[starlark(attribute)]
            #deprecated_allow
            fn #fident<'v>(this: ::starlark::values::Value<'v>) -> ::anyhow::Result<#return_type> {
                use ::starlark::values::ValueLike;
                use ::starlark::StarlarkResultExt;
                #deprecated_allow
                let this = this.downcast_ref_err::<#ident>().into_anyhow_result()?;
                #return_expr
            }
        }
    });

    let ident_str = ident.to_string();
    let ident_snake = snake(ident_str.clone());
    let methods_ident = Ident::new(&format!("{}_methods", &ident_snake), ident.span());
    let constructor_fn_ident = Ident::new(&format!("{}_constructor", &ident_snake), ident.span());

    let constructor_arms: Vec<TokenStream> = fields
        .iter()
        .filter_map(|(field, sattrs, attrs, _)| {
            if sattrs.skip
                || sattrs.any
                || sattrs.duration
                || sattrs.timestamp
                || attrs.map.is_some()
                || attrs.oneof.is_some()
                || (attrs.bytes.is_some() && attrs.repeated)
            {
                return None;
            }

            let fident = field.ident.as_ref()?;
            let fident_str = fident.to_string();

            let conversion = if attrs.optional && attrs.message {
                let inner_ty = extract_inner_type(&field.ty, "core::option::Option")?;
                let inner_str = inner_ty.to_token_stream().to_string().replace(' ', "");
                if matches!(inner_str.as_str(), "u32" | "i32" | "u64" | "i64" | "f32" | "f64" | "bool") {
                    // prost wraps proto3 optional scalars as message+optional — skip in constructor
                    return None;
                }
                quote! {
                    use ::starlark::values::ValueLike;
                    result.#fident = Some(value.downcast_ref_err::<#inner_ty>()?.clone());
                }
            } else if attrs.optional && attrs.string {
                quote! {
                    result.#fident = Some(value.unpack_str()
                        .ok_or_else(|| ::anyhow::anyhow!("field '{}' expects a string", #fident_str))?
                        .to_string());
                }
            } else if attrs.optional && (attrs.int32 || attrs.uint32 || attrs.int64 || attrs.uint64) {
                quote! {
                    result.#fident = Some(<i64 as ::starlark::values::UnpackValue>::unpack_value(value)?
                        .ok_or_else(|| ::anyhow::anyhow!("expected int"))? as _);
                }
            } else if attrs.optional && attrs.bool {
                quote! {
                    result.#fident = Some(value.unpack_bool()
                        .ok_or_else(|| ::anyhow::anyhow!("field '{}' expects a bool", #fident_str))?);
                }
            } else if attrs.optional && attrs.enumeration.is_some() {
                let enum_ty = Type::from_string(attrs.enumeration.as_ref().unwrap())
                    .expect("failed to parse enum type");
                quote! {
                    use ::starlark::values::ValueLike;
                    result.#fident = Some(if let Some(__e) = value.downcast_ref::<#enum_ty>() {
                        *__e as i32
                    } else {
                        <i32 as ::starlark::values::UnpackValue>::unpack_value(value)?
                            .ok_or_else(|| ::anyhow::anyhow!("field '{}' expects an enum member or int", #fident_str))? as i32
                    });
                }
            } else if attrs.repeated && attrs.message {
                let inner_ty = extract_inner_type(&field.ty, "prost::alloc::vec::Vec")?;
                quote! {
                    use ::starlark::values::ValueLike;
                    let list = ::starlark::values::list::ListRef::from_value(value)
                        .ok_or_else(|| ::anyhow::anyhow!("field '{}' expects a list", #fident_str))?;
                    for item in list.iter() {
                        result.#fident.push(item.downcast_ref_err::<#inner_ty>()?.clone());
                    }
                }
            } else if attrs.repeated && attrs.string {
                quote! {
                    let list = ::starlark::values::list::ListRef::from_value(value)
                        .ok_or_else(|| ::anyhow::anyhow!("field '{}' expects a list", #fident_str))?;
                    for item in list.iter() {
                        result.#fident.push(item.unpack_str()
                            .ok_or_else(|| ::anyhow::anyhow!("list items for '{}' must be strings", #fident_str))?
                            .to_string());
                    }
                }
            } else if attrs.repeated && (attrs.int32 || attrs.uint32 || attrs.int64 || attrs.uint64) {
                quote! {
                    let list = ::starlark::values::list::ListRef::from_value(value)
                        .ok_or_else(|| ::anyhow::anyhow!("field '{}' expects a list", #fident_str))?;
                    for item in list.iter() {
                        result.#fident.push(<i64 as ::starlark::values::UnpackValue>::unpack_value(item)?
                            .ok_or_else(|| ::anyhow::anyhow!("expected int"))? as _);
                    }
                }
            } else if attrs.repeated && attrs.enumeration.is_some() {
                let enum_ty = Type::from_string(attrs.enumeration.as_ref().unwrap())
                    .expect("failed to parse enum type");
                quote! {
                    use ::starlark::values::ValueLike;
                    let list = ::starlark::values::list::ListRef::from_value(value)
                        .ok_or_else(|| ::anyhow::anyhow!("field '{}' expects a list", #fident_str))?;
                    for item in list.iter() {
                        result.#fident.push(if let Some(__e) = item.downcast_ref::<#enum_ty>() {
                            *__e as i32
                        } else {
                            <i32 as ::starlark::values::UnpackValue>::unpack_value(item)?
                                .ok_or_else(|| ::anyhow::anyhow!("list items for '{}' must be enum members or ints", #fident_str))? as i32
                        });
                    }
                }
            } else if attrs.string {
                quote! {
                    result.#fident = value.unpack_str()
                        .ok_or_else(|| ::anyhow::anyhow!("field '{}' expects a string", #fident_str))?
                        .to_string();
                }
            } else if attrs.bool {
                quote! {
                    result.#fident = value.unpack_bool()
                        .ok_or_else(|| ::anyhow::anyhow!("field '{}' expects a bool", #fident_str))?;
                }
            } else if attrs.int32 || attrs.uint32 {
                quote! {
                    result.#fident = <i64 as ::starlark::values::UnpackValue>::unpack_value(value)?
                        .ok_or_else(|| ::anyhow::anyhow!("expected int"))? as _;
                }
            } else if attrs.int64 || attrs.uint64 {
                quote! {
                    result.#fident = <i64 as ::starlark::values::UnpackValue>::unpack_value(value)?
                        .ok_or_else(|| ::anyhow::anyhow!("expected int"))? as _;
                }
            } else if attrs.enumeration.is_some() {
                let enum_ty = Type::from_string(attrs.enumeration.as_ref().unwrap())
                    .expect("failed to parse enum type");
                quote! {
                    use ::starlark::values::ValueLike;
                    result.#fident = if let Some(__e) = value.downcast_ref::<#enum_ty>() {
                        *__e as i32
                    } else {
                        <i32 as ::starlark::values::UnpackValue>::unpack_value(value)?
                            .ok_or_else(|| ::anyhow::anyhow!("field '{}' expects an enum member or int", #fident_str))? as i32
                    };
                }
            } else if attrs.message {
                let ty = &field.ty;
                quote! {
                    use ::starlark::values::ValueLike;
                    result.#fident = value.downcast_ref_err::<#ty>()?.clone();
                }
            } else if attrs.bytes.is_some() {
                quote! {
                    use ::starlark::values::ValueLike;
                    let b = value.downcast_ref_err::<::starlark::values::bytes::StarlarkBytes>()?;
                    result.#fident = b.as_bytes().to_vec().into();
                }
            } else {
                return None;
            };

            Some(quote! {
                #fident_str => { #conversion },
            })
        })
        .collect();

    let repr_fields: Vec<TokenStream> = fields
        .iter()
        .filter_map(|(field, sattrs, attrs, _)| {
            if sattrs.skip
                || sattrs.duration
                || sattrs.timestamp
                || (attrs.bytes.is_some() && attrs.repeated)
            {
                return None;
            }

            let field_ident = field.ident.as_ref()?;
            let display_name = if let Some(ref rename) = sattrs.rename {
                rename.clone()
            } else {
                field_ident.to_string()
            };

            let value_fmt = if sattrs.any && attrs.optional {
                quote! {
                    match &self.#field_ident {
                        Some(v) => write!(f, "Any({})", v.type_url)?,
                        None => f.write_str("None")?,
                    }
                }
            } else if sattrs.any && attrs.repeated {
                quote! {
                    f.write_str("[")?;
                    for (i, item) in self.#field_ident.iter().enumerate() {
                        if i > 0 { f.write_str(", ")?; }
                        write!(f, "Any({})", item.type_url)?;
                    }
                    f.write_str("]")?;
                }
            } else if sattrs.any {
                quote! {
                    write!(f, "Any({})", self.#field_ident.type_url)?;
                }
            } else if attrs.oneof.is_some() {
                quote! {
                    match &self.#field_ident {
                        Some(v) => { write!(f, "{:?}", v)?; },
                        None => f.write_str("None")?,
                    }
                }
            } else if attrs.map.is_some() {
                quote! {
                    f.write_str("{")?;
                    let mut __map_first = true;
                    for (k, v) in &self.#field_ident {
                        if !__map_first { f.write_str(", ")?; }
                        __map_first = false;
                        write!(f, "{:?}: {:?}", k, v)?;
                    }
                    f.write_str("}")?;
                }
            } else if attrs.repeated {
                let item_fmt = if attrs.string {
                    quote! { write!(f, "\"{}\"", item)?; }
                } else if attrs.bool {
                    quote! { f.write_str(if *item { "True" } else { "False" })?; }
                } else if attrs.message {
                    quote! { write!(f, "{}", item)?; }
                } else {
                    quote! { write!(f, "{}", item)?; }
                };
                quote! {
                    f.write_str("[")?;
                    for (i, item) in self.#field_ident.iter().enumerate() {
                        if i > 0 { f.write_str(", ")?; }
                        #item_fmt
                    }
                    f.write_str("]")?;
                }
            } else if attrs.optional {
                let some_fmt = if attrs.string {
                    quote! { write!(f, "\"{}\"", v)?; }
                } else if attrs.bool {
                    quote! { f.write_str(if *v { "True" } else { "False" })?; }
                } else if attrs.message {
                    quote! { write!(f, "{}", v)?; }
                } else {
                    quote! { write!(f, "{}", v)?; }
                };
                quote! {
                    match &self.#field_ident {
                        Some(v) => { #some_fmt },
                        None => f.write_str("None")?,
                    }
                }
            } else if attrs.string {
                quote! { write!(f, "\"{}\"", &self.#field_ident)?; }
            } else if attrs.bool {
                quote! { f.write_str(if self.#field_ident { "True" } else { "False" })?; }
            } else if attrs.int32 || attrs.uint32 || attrs.int64 || attrs.uint64 {
                quote! { write!(f, "{}", self.#field_ident)?; }
            } else if attrs.enumeration.is_some() {
                quote! { write!(f, "{}", self.#field_ident)?; }
            } else if attrs.message {
                quote! { write!(f, "{}", self.#field_ident)?; }
            } else if attrs.bytes.is_some() {
                quote! { write!(f, "<{} bytes>", self.#field_ident.len())?; }
            } else {
                return None;
            };

            Some(quote! {
                if !__repr_first { f.write_str(", ")?; }
                __repr_first = false;
                f.write_str(#display_name)?;
                f.write_str("=")?;
                #value_fmt
            })
        })
        .collect();

    let display_body = if repr_fields.is_empty() {
        quote! {
            f.write_str(#ident_str)?;
            f.write_str("()")?;
            Ok(())
        }
    } else {
        quote! {
            f.write_str(#ident_str)?;
            f.write_str("(")?;
            let mut __repr_first = true;
            #(#repr_fields)*
            f.write_str(")")?;
            Ok(())
        }
    };

    let repr_fields_pretty: Vec<TokenStream> = fields
        .iter()
        .filter_map(|(field, sattrs, attrs, _)| {
            if sattrs.skip
                || sattrs.duration
                || sattrs.timestamp
                || (attrs.bytes.is_some() && attrs.repeated)
            {
                return None;
            }

            let field_ident = field.ident.as_ref()?;
            let display_name = if let Some(ref rename) = sattrs.rename {
                rename.clone()
            } else {
                field_ident.to_string()
            };

            let value_fmt = if sattrs.any && attrs.optional {
                quote! {
                    match &self.#field_ident {
                        Some(v) => { write!(__col, "Any({})", v.type_url).unwrap(); },
                        None => __col.push_str("None"),
                    }
                }
            } else if sattrs.any && attrs.repeated {
                quote! {
                    __col.push_str("[");
                    for (__i, __item) in self.#field_ident.iter().enumerate() {
                        if __i > 0 { __col.push_str(", "); }
                        write!(__col, "Any({})", __item.type_url).unwrap();
                    }
                    __col.push_str("]");
                }
            } else if sattrs.any {
                quote! {
                    write!(__col, "Any({})", self.#field_ident.type_url).unwrap();
                }
            } else if attrs.oneof.is_some() {
                quote! {
                    match &self.#field_ident {
                        Some(v) => { write!(__col, "{:?}", v).unwrap(); },
                        None => __col.push_str("None"),
                    }
                }
            } else if attrs.map.is_some() {
                quote! {
                    if self.#field_ident.is_empty() {
                        __col.push_str("{}");
                    } else {
                        __col.push_str("{");
                        let mut __map_first = true;
                        for (k, v) in &self.#field_ident {
                            if !__map_first { __col.push_str(","); }
                            __map_first = false;
                            __col.push_str("\n");
                            for _ in 0..(__inner + 2) { __col.push(' '); }
                            write!(__col, "{:?}: {:?}", k, v).unwrap();
                        }
                        __col.push_str("\n");
                        for _ in 0..__inner { __col.push(' '); }
                        __col.push_str("}");
                    }
                }
            } else if attrs.repeated && attrs.message {
                quote! {
                    if self.#field_ident.is_empty() {
                        __col.push_str("[]");
                    } else {
                        __col.push_str("[");
                        for (__i, __item) in self.#field_ident.iter().enumerate() {
                            if __i > 0 { __col.push_str(","); }
                            __col.push_str("\n");
                            for _ in 0..(__inner + 2) { __col.push(' '); }
                            __item.__starbuf_pretty(__col, __inner + 2);
                        }
                        __col.push_str("\n");
                        for _ in 0..__inner { __col.push(' '); }
                        __col.push_str("]");
                    }
                }
            } else if attrs.repeated {
                let item_fmt = if attrs.string {
                    quote! { write!(__col, "\"{}\"", __item).unwrap(); }
                } else if attrs.bool {
                    quote! { __col.push_str(if *__item { "True" } else { "False" }); }
                } else {
                    quote! { write!(__col, "{}", __item).unwrap(); }
                };
                quote! {
                    __col.push_str("[");
                    for (__i, __item) in self.#field_ident.iter().enumerate() {
                        if __i > 0 { __col.push_str(", "); }
                        #item_fmt
                    }
                    __col.push_str("]");
                }
            } else if attrs.optional {
                let is_real_message = attrs.message && {
                    let is_scalar =
                        extract_inner_type(&field.ty, "core::option::Option").map_or(false, |ty| {
                            let s = ty.to_token_stream().to_string().replace(' ', "");
                            matches!(
                                s.as_str(),
                                "u32" | "i32" | "u64" | "i64" | "f32" | "f64" | "bool"
                            )
                        });
                    !is_scalar
                };
                let some_fmt = if is_real_message {
                    quote! { v.__starbuf_pretty(__col, __inner); }
                } else if attrs.string {
                    quote! { write!(__col, "\"{}\"", v).unwrap(); }
                } else if attrs.bool {
                    quote! { __col.push_str(if *v { "True" } else { "False" }); }
                } else {
                    quote! { write!(__col, "{}", v).unwrap(); }
                };
                quote! {
                    match &self.#field_ident {
                        Some(v) => { #some_fmt },
                        None => __col.push_str("None"),
                    }
                }
            } else if attrs.string {
                quote! { write!(__col, "\"{}\"", &self.#field_ident).unwrap(); }
            } else if attrs.bool {
                quote! { __col.push_str(if self.#field_ident { "True" } else { "False" }); }
            } else if attrs.int32 || attrs.uint32 || attrs.int64 || attrs.uint64 {
                quote! { write!(__col, "{}", self.#field_ident).unwrap(); }
            } else if attrs.enumeration.is_some() {
                quote! { write!(__col, "{}", self.#field_ident).unwrap(); }
            } else if attrs.message {
                quote! { self.#field_ident.__starbuf_pretty(__col, __inner); }
            } else if attrs.bytes.is_some() {
                quote! { write!(__col, "<{} bytes>", self.#field_ident.len()).unwrap(); }
            } else {
                return None;
            };

            Some(quote! {
                if !__repr_first { __col.push_str(","); }
                __repr_first = false;
                __col.push_str("\n");
                for _ in 0..__inner { __col.push(' '); }
                __col.push_str(#display_name);
                __col.push_str("=");
                #value_fmt
            })
        })
        .collect();

    let pretty_body = if repr_fields_pretty.is_empty() {
        quote! {
            __col.push_str(#ident_str);
            __col.push_str("()");
        }
    } else {
        quote! {
            use ::std::fmt::Write;
            let __inner = __indent + 2;
            __col.push_str(#ident_str);
            __col.push_str("(");
            let mut __repr_first = true;
            #(#repr_fields_pretty)*
            __col.push_str("\n");
            for _ in 0..__indent { __col.push(' '); }
            __col.push_str(")");
        }
    };

    let expanded = quote! {
        #struct_deprecated_allow
        impl #ident {
            #[doc(hidden)]
            pub fn __starbuf_pretty(&self, __col: &mut String, __indent: usize) {
                #pretty_body
            }
        }

        #struct_deprecated_allow
        impl ::std::fmt::Display for #ident {
            fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                #display_body
            }
        }

        impl<'v> ::starlark::values::AllocValue<'v> for #ident {
            fn alloc_value(self, heap: ::starlark::values::Heap<'v>) -> ::starlark::values::Value<'v> {
                heap.alloc_simple(self)
            }
        }

        #[::starlark::values::starlark_value(type = #ident_snake)]
        impl<'v> ::starlark::values::StarlarkValue<'v> for #ident {
            fn get_methods() -> ::core::option::Option<&'static ::starlark::environment::Methods> {
                static RES: ::starlark::environment::MethodsStatic =
                    ::starlark::environment::MethodsStatic::new(stringify!(#methods_ident), #methods_ident);
                Some(RES.methods())
            }

            fn collect_repr(&self, collector: &mut String) {
                self.__starbuf_pretty(collector, 0);
            }
        }

        #[::starlark::starlark_module]
        pub(crate) fn #methods_ident(registry: &mut ::starlark::environment::MethodsBuilder) {
            #(#starlark_attributes)*

            fn encode<'v>(this: ::starlark::values::Value<'v>) -> ::anyhow::Result<::starlark::values::bytes::StarlarkBytes> {
                use ::starlark::values::ValueLike;
                use ::starlark::StarlarkResultExt;
                use ::prost::Message;
                let this = this.downcast_ref_err::<#ident>().into_anyhow_result()?;
                Ok(::starlark::values::bytes::StarlarkBytes::new(&this.encode_to_vec()))
            }

            fn parse_from_delimited<'v>(
                this: ::starlark::values::Value<'v>,
                #[starlark(require = pos)] input: ::starlark::values::Value<'v>,
                heap: ::starlark::values::Heap<'v>,
            ) -> ::anyhow::Result<::starlark::values::Value<'v>> {
                use ::starlark::values::ValueLike;

                // Try StarlarkBytes
                if let Some(bytes) = input.downcast_ref::<::starlark::values::bytes::StarlarkBytes>() {
                    let source = ::starbuf_types::delimited::ReadSource::Bytes(
                        ::std::io::Cursor::new(bytes.as_bytes().to_vec())
                    );
                    return Ok(heap.alloc_simple(
                        ::starbuf_types::delimited::DelimitedMessageIterator::new(
                            source,
                            Box::new(|bytes: &[u8]| -> ::anyhow::Result<Box<dyn ::starbuf_types::any_registry::AnyAllocatable>> {
                                let msg = <#ident as ::prost::Message>::decode(bytes)?;
                                Ok(Box::new(msg))
                            }),
                        )
                    ));
                }
                // Try Readable
                if let Some(readable) = input.downcast_ref::<::axl_types::stream::Readable>() {
                    let source = ::starbuf_types::delimited::ReadSource::Stream(
                        readable.to_boxed_read()
                    );
                    return Ok(heap.alloc_simple(
                        ::starbuf_types::delimited::DelimitedMessageIterator::new(
                            source,
                            Box::new(|bytes: &[u8]| -> ::anyhow::Result<Box<dyn ::starbuf_types::any_registry::AnyAllocatable>> {
                                let msg = <#ident as ::prost::Message>::decode(bytes)?;
                                Ok(Box::new(msg))
                            }),
                        )
                    ));
                }
                Err(::anyhow::anyhow!("expected bytes or readable stream"))
            }
        }

        #[::starlark::starlark_module]
        pub fn #constructor_fn_ident(globals: &mut ::starlark::environment::GlobalsBuilder) {
            #struct_deprecated_allow
            fn #ident<'v>(
                #[starlark(kwargs)] kwargs: ::starlark::collections::SmallMap<&str, ::starlark::values::Value<'v>>,
            ) -> ::starlark::Result<#ident> {
                #[allow(deprecated)]
                let mut result = #ident::default();
                for (key, val) in kwargs.iter() {
                    let value = *val;
                    #[allow(deprecated)]
                    match *key {
                        #(#constructor_arms)*
                        other => return Err(::anyhow::anyhow!(
                            "unknown field '{}' for {}", other, stringify!(#ident)
                        ).into()),
                    }
                }
                Ok(result)
            }
        }
    };

    Ok(expanded)
}

#[proc_macro_derive(Message, attributes(prost, starbuf))]
pub fn message(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    try_message(input.into()).unwrap().into()
}

/// Check if a type path ends with `prost_types::Any`.
fn is_prost_any_type(ty: &Type) -> bool {
    if let Type::Path(p) = ty {
        let segments: Vec<String> = p
            .path
            .segments
            .iter()
            .map(|s| s.ident.to_string())
            .collect();
        // Match `::prost_types::Any` or `prost_types::Any`
        segments.ends_with(&["prost_types".to_string(), "Any".to_string()])
    } else {
        false
    }
}

fn try_oneof(input: TokenStream) -> Result<TokenStream, Error> {
    let input: DeriveInput = syn::parse2(input)?;

    let ident = input.ident;

    let variants = match input.data {
        Data::Enum(DataEnum { variants, .. }) => variants,
        Data::Struct(..) => bail!("oneof can not be derived for a struct"),
        Data::Union(..) => bail!("oneof can not be derived for a union"),
    };

    let mut fields: Vec<(FieldsUnnamed, Ident, ProstAttrs)> = Vec::new();

    for variant in variants {
        let attrs = ProstAttrs::from_variant(&variant).expect("failed to parse attributes");
        match &variant.fields {
            Fields::Unnamed(un) => fields.push((un.clone(), variant.ident.clone(), attrs)),
            _ => continue,
        };
    }

    let starlark_types = fields.iter().map(|(field, _, attrs)| {
        let inner_ty = field.unnamed.first().map(|f| &f.ty);
        let is_any = inner_ty.map_or(false, is_prost_any_type);

        if is_any {
            quote! { ::starlark::typing::Ty::starlark_value::<::starbuf_types::SBAny>() }
        } else if attrs.string {
            quote! { ::starlark::typing::Ty::string() }
        } else if attrs.int32 || attrs.int64 || attrs.uint32 || attrs.uint64 {
            quote! { ::starlark::typing::Ty::int() }
        } else if attrs.bytes.is_some() {
            quote! { <::starlark::values::bytes::StarlarkBytes as ::starlark::values::type_repr::StarlarkTypeRepr>::starlark_type_repr() }
        } else {
            let ty = &field.unnamed;
            quote! {
                ::starlark::typing::Ty::starlark_value::<#ty>()
            }
        }
    });

    let alloc = fields.iter().map(|(field, variant_ident, attrs)| {
        let inner_ty = field.unnamed.first().map(|f| &f.ty);
        let is_any = inner_ty.map_or(false, is_prost_any_type);

        if is_any {
            quote! {
                Self::#variant_ident(value) => heap.alloc(::starbuf_types::SBAny::from_prost(&value))
            }
        } else if attrs.string {
            quote! {
                Self::#variant_ident(value) =>  {
                    use starlark::values::ValueLike;
                    heap.alloc_str(value.as_str()).to_value()
                }
            }
        } else if attrs.bytes.is_some() {
            quote! {
                Self::#variant_ident(value) => {
                    heap.alloc(::starlark::values::bytes::StarlarkBytes::new(value.as_ref()))
                }
            }
        } else {
            quote! {
                Self::#variant_ident(value) => heap.alloc(value)
            }
        }
    });

    let expanded = quote! {
        impl starlark::values::type_repr::StarlarkTypeRepr for #ident {
            type Canonical = Self;

            fn starlark_type_repr() -> ::starlark::typing::Ty {
                ::starlark::typing::Ty::unions(vec![#(#starlark_types,)*])
            }
        }

        impl<'v> ::starlark::values::AllocValue<'v> for #ident {
            fn alloc_value(self, heap: starlark::values::Heap<'v>) -> ::starlark::values::Value<'v> {
                match self {
                    #(#alloc,)*
                }
            }
        }
    };

    Ok(expanded)
}

#[proc_macro_derive(Oneof, attributes(prost))]
pub fn oneof(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    try_oneof(input.into()).unwrap().into()
}

fn extract_inner_type(ty: &Type, expected_path: &str) -> Option<Type> {
    if let Type::Path(p) = ty {
        let tys = p
            .path
            .segments
            .iter()
            .map(|i| i.ident.to_string())
            .collect::<Vec<_>>()
            .join("::");
        if tys == expected_path {
            if let Some(last_seg) = p.path.segments.last() {
                if let syn::PathArguments::AngleBracketed(args) = &last_seg.arguments {
                    if let Some(syn::GenericArgument::Type(inner_ty)) = args.args.first() {
                        return Some(inner_ty.clone());
                    }
                }
            }
        }
    }
    None
}

fn snake(s: String) -> String {
    let mut result = String::new();
    let mut chars = s.chars().peekable();

    while let Some(c) = chars.next() {
        if c.is_ascii_uppercase() {
            // Add an underscore before a new word, unless it's the very first character
            if !result.is_empty() && result.chars().last().unwrap() != '_' {
                result.push('_');
            }
            result.push(c.to_ascii_lowercase());
        } else {
            result.push(c);
        }
    }
    result
}

fn try_enumeration(input: TokenStream) -> Result<TokenStream, Error> {
    let input: DeriveInput = syn::parse2(input)?;
    let ident = input.ident;

    let punctuated_variants = match input.data {
        Data::Enum(DataEnum { variants, .. }) => variants,
        Data::Struct(_) => bail!("enumeration can not be derived for a struct"),
        Data::Union(..) => bail!("enumeration can not be derived for a union"),
    };

    // Collect variant idents (discriminants must be present, but their values
    // come from prost's `as_str_name`/`from_str_name`, so we don't need them).
    let mut variant_idents: Vec<Ident> = Vec::new();
    for Variant {
        ident,
        fields,
        discriminant,
        ..
    } in punctuated_variants
    {
        match fields {
            Fields::Unit => (),
            Fields::Named(_) | Fields::Unnamed(_) => {
                bail!("enumeration variants may not have fields")
            }
        }
        if discriminant.is_none() {
            bail!("enumeration variants must have a discriminant");
        }
        variant_idents.push(ident);
    }

    // The enum value is its own Starlark type: each variant is an instance
    // carrying the discriminant, displayed as its proto SCREAMING name
    // (`SHA256`). `equals` is string-compatible (case-insensitive against the
    // proto name) so existing `field == "sha256"` comparisons keep working,
    // and also compares against the raw discriminant int. Members are reached
    // through a sibling `<Enum>Members` namespace value registered under the
    // enum's name, so `pkg.mod.Value.SHA256` resolves to an instance.
    let ident_snake = snake(ident.to_string());
    let members_ident = Ident::new(&format!("{}Members", ident), ident.span());
    let members_type_str = format!("{}_members", ident_snake);

    let dir_names = variant_idents.iter().map(|v| {
        quote! { #ident::#v.as_str_name().to_string() }
    });

    // `starlark_str` reproduces the legacy read format: the snake_case of the
    // *Rust* variant ident (e.g. `Sha256` -> "sha256"). Enum-typed message
    // fields read back through this, so existing `field == "sha256"`
    // comparisons keep working unchanged (and prefix-stripped variants keep
    // their old form rather than the full proto name).
    let str_arms = variant_idents.iter().map(|v| {
        let s = snake(v.to_string());
        quote! { Self::#v => #s }
    });

    let expanded = quote! {
        impl #ident {
            /// Legacy snake_case string form used by enum-typed message-field
            /// reads (back-compat with the pre-typed-enum behavior).
            pub fn starlark_str(self) -> &'static str {
                match self {
                    #(#str_arms),*
                }
            }
        }

        impl ::std::fmt::Display for #ident {
            fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                f.write_str(self.as_str_name())
            }
        }

        ::starlark::starlark_simple_value!(#ident);

        #[::starlark::values::starlark_value(type = #ident_snake)]
        impl<'v> ::starlark::values::StarlarkValue<'v> for #ident {
            fn equals(&self, other: ::starlark::values::Value<'v>) -> ::starlark::Result<bool> {
                use ::starlark::values::ValueLike;
                if let ::std::option::Option::Some(o) = other.downcast_ref::<#ident>() {
                    return ::std::result::Result::Ok(self == o);
                }
                if let ::std::option::Option::Some(i) = other.unpack_i32() {
                    return ::std::result::Result::Ok(*self as i32 == i);
                }
                if let ::std::option::Option::Some(s) = other.unpack_str() {
                    return ::std::result::Result::Ok(s.eq_ignore_ascii_case(self.as_str_name()));
                }
                ::std::result::Result::Ok(false)
            }
        }

        /// Members namespace for the proto enum: exposes each variant by its
        /// proto name (e.g. `.SHA256`) as a typed instance of the enum.
        #[derive(
            ::std::fmt::Debug,
            ::std::clone::Clone,
            ::std::marker::Copy,
            ::allocative::Allocative,
            ::starlark::values::NoSerialize,
            ::starlark::values::ProvidesStaticType
        )]
        pub struct #members_ident;

        impl ::std::fmt::Display for #members_ident {
            fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                f.write_str(#members_type_str)
            }
        }

        ::starlark::starlark_simple_value!(#members_ident);

        #[::starlark::values::starlark_value(type = #members_type_str)]
        impl<'v> ::starlark::values::StarlarkValue<'v> for #members_ident {
            fn get_attr(
                &self,
                attr: &str,
                heap: ::starlark::values::Heap<'v>,
            ) -> ::std::option::Option<::starlark::values::Value<'v>> {
                #ident::from_str_name(attr).map(|v| heap.alloc(v))
            }

            fn dir_attr(&self) -> ::std::vec::Vec<::std::string::String> {
                ::std::vec![ #(#dir_names),* ]
            }
        }
    };

    Ok(expanded)
}

#[proc_macro_derive(Enumeration, attributes(prost))]
pub fn enumeration(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    try_enumeration(input.into()).unwrap().into()
}

fn try_service(attr: TokenStream, item: TokenStream) -> Result<TokenStream, Error> {
    let (client_ty, methods) = parse_service_attr(attr)?;

    let input: ItemStruct = syn::parse2(item)?;
    let ident = &input.ident;

    let handle_ident = Ident::new(&format!("{}ClientHandle", ident), ident.span());
    // Exported constructor name (see also #ctor_ident below): the .axl
    // surface refers to clients as `<ServiceName>Client`, matching the
    // server-side `<ServiceName>Service` from `service_server`.
    let ctor_ident = Ident::new(&format!("{}Client", ident), ident.span());
    let ident_snake = snake(ident.to_string());
    let methods_ident = Ident::new(&format!("{}_client_methods", ident_snake), ident.span());
    let module_ident = Ident::new(&format!("{}_client_module", ident_snake), ident.span());
    let starlark_type = format!("{}_client", ident_snake);

    // Generate stream handle types for streaming methods.
    let stream_types: Vec<TokenStream> = methods.iter().filter(|rpc| rpc.streaming).map(|rpc| {
        let rpc_name = &rpc.name;
        let resp = &rpc.response;

        let stream_ident = Ident::new(
            &format!("{}{}Stream", handle_ident, rpc_name),
            rpc_name.span(),
        );
        let stream_starlark_type = format!(
            "{}_{}",
            starlark_type,
            snake(rpc_name.to_string())
        );
        let stream_methods_ident = Ident::new(
            &format!("{}_{}_stream_methods", ident_snake, snake(rpc_name.to_string())),
            rpc_name.span(),
        );

        quote! {
            /// Response stream of a server-streaming call. Iterating it, or
            /// polling it with `try_next()`, yields messages until the server
            /// ends the stream. An error status from the server or a broken
            /// connection also ends it: `done()` turns true and `error()`
            /// returns that status, so a caller tells a cut-off stream from a
            /// complete one by checking `error()` once iteration stops.
            #[derive(Debug, ::allocative::Allocative, ::starlark::values::NoSerialize,
                     ::starlark::values::ProvidesStaticType, ::starlark::values::Trace)]
            pub struct #stream_ident {
                #[allocative(skip)]
                rt: ::tokio::runtime::Handle,
                #[allocative(skip)]
                stream: ::std::cell::RefCell<::std::option::Option<::tonic::codec::Streaming<#resp>>>,
                #[allocative(skip)]
                error: ::std::cell::RefCell<::std::option::Option<::axl_types::grpc_status::GrpcStatus>>,
            }

            impl #stream_ident {
                /// Turns one read's result into the message it carried, if
                /// any, closing the stream at its end and recording the
                /// status in `error` when it ended on one.
                fn settle(
                    &self,
                    stream_opt: &mut ::std::option::Option<::tonic::codec::Streaming<#resp>>,
                    result: ::std::result::Result<::std::option::Option<#resp>, ::tonic::Status>,
                ) -> ::std::option::Option<#resp> {
                    match result {
                        Ok(Some(msg)) => Some(msg),
                        Ok(None) => {
                            *stream_opt = None;
                            None
                        }
                        Err(status) => {
                            *stream_opt = None;
                            *self.error.borrow_mut() = Some(::axl_types::grpc_status::GrpcStatus::new(
                                status.code() as i32,
                                status.message(),
                            ));
                            None
                        }
                    }
                }
            }

            impl ::std::fmt::Display for #stream_ident {
                fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                    write!(f, stringify!(#stream_ident))
                }
            }

            impl<'v> ::starlark::values::AllocValue<'v> for #stream_ident {
                fn alloc_value(self, heap: ::starlark::values::Heap<'v>) -> ::starlark::values::Value<'v> {
                    heap.alloc_complex_no_freeze(self)
                }
            }

            #[::starlark::starlark_module]
            fn #stream_methods_ident(registry: &mut ::starlark::environment::MethodsBuilder) {
                /// Returns the next message without blocking, or `None` when
                /// none has arrived yet or the stream has ended. Use `done()`
                /// to tell the two apart, and `error()` to tell an error
                /// from a normal end.
                fn try_next<'v>(this: ::starlark::values::Value<'v>) -> ::anyhow::Result<::starlark::values::none::NoneOr<#resp>> {
                    use ::starlark::values::ValueLike;
                    use ::starlark::StarlarkResultExt;
                    let this = this.downcast_ref_err::<#stream_ident>().into_anyhow_result()?;
                    let mut stream_opt = this.stream.borrow_mut();
                    let Some(stream) = stream_opt.as_mut() else {
                        return Ok(::starlark::values::none::NoneOr::None);
                    };
                    let Ok(result) = this.rt.block_on(::tokio::time::timeout(
                        ::std::time::Duration::ZERO,
                        stream.message(),
                    )) else {
                        return Ok(::starlark::values::none::NoneOr::None);
                    };
                    Ok(::starlark::values::none::NoneOr::from_option(this.settle(&mut stream_opt, result)))
                }

                /// Returns `True` once the stream has ended, normally or on
                /// an error.
                fn done<'v>(this: ::starlark::values::Value<'v>) -> ::anyhow::Result<bool> {
                    use ::starlark::values::ValueLike;
                    use ::starlark::StarlarkResultExt;
                    let this = this.downcast_ref_err::<#stream_ident>().into_anyhow_result()?;
                    Ok(this.stream.borrow().is_none())
                }

                /// Returns the `grpc.Status` (`code`, `message`) the stream
                /// ended on: the server's error status, or `UNAVAILABLE`,
                /// `UNKNOWN` and the like for a broken connection. Returns
                /// `None` while the stream is open and after a normal end,
                /// so check it once iteration stops before treating what
                /// arrived as complete.
                fn error<'v>(this: ::starlark::values::Value<'v>) -> ::anyhow::Result<::starlark::values::none::NoneOr<::axl_types::grpc_status::GrpcStatus>> {
                    use ::starlark::values::ValueLike;
                    use ::starlark::StarlarkResultExt;
                    let this = this.downcast_ref_err::<#stream_ident>().into_anyhow_result()?;
                    Ok(::starlark::values::none::NoneOr::from_option(this.error.borrow().clone()))
                }
            }

            #[::starlark::values::starlark_value(type = #stream_starlark_type)]
            impl<'v> ::starlark::values::StarlarkValue<'v> for #stream_ident {
                fn get_methods() -> ::core::option::Option<&'static ::starlark::environment::Methods> {
                    static RES: ::starlark::environment::MethodsStatic =
                        ::starlark::environment::MethodsStatic::new(stringify!(#stream_methods_ident), #stream_methods_ident);
                    Some(RES.methods())
                }

                unsafe fn iterate(
                    &self,
                    me: ::starlark::values::Value<'v>,
                    _heap: ::starlark::values::Heap<'v>,
                ) -> ::starlark::Result<::starlark::values::Value<'v>> {
                    Ok(me)
                }

                unsafe fn iter_next(
                    &self,
                    _index: usize,
                    heap: ::starlark::values::Heap<'v>,
                ) -> ::core::option::Option<::starlark::values::Value<'v>> {
                    use ::starlark::values::AllocValue;
                    let mut stream_opt = self.stream.borrow_mut();
                    let stream = stream_opt.as_mut()?;
                    let result = self.rt.block_on(stream.message());
                    self.settle(&mut stream_opt, result).map(|msg| msg.alloc_value(heap))
                }

                unsafe fn iter_stop(&self) {}
            }
        }
    }).collect();

    let rpc_methods = methods.iter().map(|rpc| {
        let rpc_name = &rpc.name;
        let rpc_method = &rpc.method;
        let req = &rpc.request;
        let resp = &rpc.response;

        if rpc.request_streaming {
            // Client-streaming: the .axl call takes a list of request
            // messages, which we feed to tonic as a ready-made stream.
            // Good enough for bounded uploads (ByteStream.Write of
            // already-materialized chunks); incremental producers would
            // need an iterator-driven bridge, which no caller needs yet.
            quote! {
                fn #rpc_name<'v>(
                    this: ::starlark::values::Value<'v>,
                    reqs: ::starlark::values::Value<'v>,
                ) -> ::starlark::Result<#resp> {
                    use ::starlark::values::ValueLike;
                    let handle = this.downcast_ref_err::<#handle_ident>()?;

                    let list = ::starlark::values::list::ListRef::from_value(reqs)
                        .ok_or_else(|| ::starlark::Error::from(::anyhow::anyhow!(
                            "expected a list of request messages, got {}", reqs.get_type())))?;
                    let mut messages: ::std::vec::Vec<#req> =
                        ::std::vec::Vec::with_capacity(list.len());
                    for item in list.iter() {
                        messages.push(item.downcast_ref_err::<#req>()?.clone());
                    }

                    let client = handle.client.get()
                        .ok_or_else(|| ::starlark::Error::from(::anyhow::anyhow!(
                            "service not connected; call .connect(ctx) first")))?
                        .clone();
                    let rt = handle.rt.get()
                        .ok_or_else(|| ::starlark::Error::from(::anyhow::anyhow!(
                            "service not connected; call .connect(ctx) first")))?
                        .clone();

                    let headers = handle.headers.clone();

                    let resp = rt.block_on(async move {
                        let mut c = client.as_ref().clone();
                        let mut request = ::tonic::Request::new(
                            ::tokio_stream::iter(messages),
                        );
                        for (key, value) in &headers {
                            request.metadata_mut().insert(
                                key.parse::<::tonic::metadata::MetadataKey<::tonic::metadata::Ascii>>()
                                    .map_err(|e| ::anyhow::anyhow!("invalid header key '{}': {}", key, e))?,
                                value.parse::<::tonic::metadata::MetadataValue<::tonic::metadata::Ascii>>()
                                    .map_err(|e| ::anyhow::anyhow!("invalid header value: {}", e))?,
                            );
                        }
                        let resp = c
                            .#rpc_method(request)
                            .await
                            .map_err(::anyhow::Error::new)?
                            .into_inner();
                        Ok::<#resp, ::anyhow::Error>(resp)
                    })
                    .map_err(|e| ::starlark::Error::from(::anyhow::anyhow!(e)))?;

                    Ok(resp)
                }
            }
        } else if rpc.streaming {
            let stream_ident = Ident::new(
                &format!("{}{}Stream", handle_ident, rpc_name),
                rpc_name.span(),
            );
            quote! {
                fn #rpc_name<'v>(
                    this: ::starlark::values::Value<'v>,
                    req: ::starlark::values::Value<'v>,
                    heap: ::starlark::values::Heap<'v>,
                ) -> ::starlark::Result<::starlark::values::Value<'v>> {
                    use ::starlark::values::ValueLike;
                    use ::starlark::values::AllocValue;
                    let handle = this.downcast_ref_err::<#handle_ident>()?;
                    let req = req.downcast_ref_err::<#req>()?.clone();

                    let client = handle.client.get()
                        .ok_or_else(|| ::starlark::Error::from(::anyhow::anyhow!(
                            "service not connected; call .connect(ctx) first")))?
                        .clone();
                    let rt = handle.rt.get()
                        .ok_or_else(|| ::starlark::Error::from(::anyhow::anyhow!(
                            "service not connected; call .connect(ctx) first")))?
                        .clone();

                    let headers = handle.headers.clone();

                    let stream = rt.block_on(async move {
                        let mut c = client.as_ref().clone();
                        let mut request = ::tonic::Request::new(req);
                        for (key, value) in &headers {
                            request.metadata_mut().insert(
                                key.parse::<::tonic::metadata::MetadataKey<::tonic::metadata::Ascii>>()
                                    .map_err(|e| ::anyhow::anyhow!("invalid header key '{}': {}", key, e))?,
                                value.parse::<::tonic::metadata::MetadataValue<::tonic::metadata::Ascii>>()
                                    .map_err(|e| ::anyhow::anyhow!("invalid header value: {}", e))?,
                            );
                        }
                        Ok::<_, ::anyhow::Error>(
                            c.#rpc_method(request)
                                .await
                                .map_err(::anyhow::Error::new)?
                                .into_inner()
                        )
                    })
                    .map_err(|e| ::starlark::Error::from(::anyhow::anyhow!(e)))?;

                    Ok(#stream_ident {
                        rt,
                        stream: ::std::cell::RefCell::new(Some(stream)),
                        error: ::std::cell::RefCell::new(None),
                    }.alloc_value(heap))
                }
            }
        } else {
            quote! {
                fn #rpc_name<'v>(
                    this: ::starlark::values::Value<'v>,
                    req: ::starlark::values::Value<'v>,
                ) -> ::starlark::Result<#resp> {
                    use ::starlark::values::ValueLike;
                    let handle = this.downcast_ref_err::<#handle_ident>()?;
                    let req = req.downcast_ref_err::<#req>()?.clone();

                    let client = handle.client.get()
                        .ok_or_else(|| ::starlark::Error::from(::anyhow::anyhow!(
                            "service not connected; call .connect(ctx) first")))?
                        .clone();
                    let rt = handle.rt.get()
                        .ok_or_else(|| ::starlark::Error::from(::anyhow::anyhow!(
                            "service not connected; call .connect(ctx) first")))?
                        .clone();

                    let headers = handle.headers.clone();

                    let resp = rt.block_on(async move {
                        let mut c = client.as_ref().clone();
                        let mut request = ::tonic::Request::new(req);
                        for (key, value) in &headers {
                            request.metadata_mut().insert(
                                key.parse::<::tonic::metadata::MetadataKey<::tonic::metadata::Ascii>>()
                                    .map_err(|e| ::anyhow::anyhow!("invalid header key '{}': {}", key, e))?,
                                value.parse::<::tonic::metadata::MetadataValue<::tonic::metadata::Ascii>>()
                                    .map_err(|e| ::anyhow::anyhow!("invalid header value: {}", e))?,
                            );
                        }
                        let resp = c
                            .#rpc_method(request)
                            .await
                            .map_err(::anyhow::Error::new)?
                            .into_inner();
                        Ok::<#resp, ::anyhow::Error>(resp)
                    })
                    .map_err(|e| ::starlark::Error::from(::anyhow::anyhow!(e)))?;

                    Ok(resp)
                }
            }
        }
    });

    let expanded = quote! {
        #(#stream_types)*

        #[derive(Debug, ::allocative::Allocative, ::starlark::values::NoSerialize, ::starlark::values::ProvidesStaticType)]
        pub struct #handle_ident {
            uri: String,
            headers: Vec<(String, String)>,
            timeout: ::std::time::Duration,
            #[allocative(skip)]
            client: ::std::sync::OnceLock<::std::sync::Arc<#client_ty<::tonic::transport::Channel>>>,
            #[allocative(skip)]
            rt: ::std::sync::OnceLock<::tokio::runtime::Handle>,
        }

        unsafe impl<'v> ::starlark::values::Trace<'v> for #handle_ident {
            fn trace(&mut self, _tracer: &::starlark::values::Tracer<'v>) {}
        }

        impl ::std::fmt::Display for #handle_ident {
            fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                write!(f, stringify!(#handle_ident))
            }
        }

        impl<'v> ::starlark::values::AllocValue<'v> for #handle_ident {
            fn alloc_value(self, heap: ::starlark::values::Heap<'v>) -> ::starlark::values::Value<'v> {
                heap.alloc_simple(self)
            }
        }

        #[::starlark::values::starlark_value(type = #starlark_type)]
        impl<'v> ::starlark::values::StarlarkValue<'v> for #handle_ident {
            fn get_methods() -> ::core::option::Option<&'static ::starlark::environment::Methods> {
                static RES: ::starlark::environment::MethodsStatic =
                    ::starlark::environment::MethodsStatic::new(stringify!(#methods_ident), #methods_ident);
                Some(RES.methods())
            }
        }

        #[::starlark::starlark_module]
        pub(crate) fn #methods_ident(registry: &mut ::starlark::environment::MethodsBuilder) {
            fn connect<'v>(
                this: ::starlark::values::Value<'v>,
                ctx: ::starlark::values::Value<'v>,
            ) -> ::starlark::Result<::starlark::values::none::NoneType> {
                use ::starlark::values::ValueLike;
                let handle = this.downcast_ref_err::<#handle_ident>()?;

                // Normalize grpcs:// to https://
                let uri = if handle.uri.starts_with("grpcs://") {
                    format!("https://{}", &handle.uri["grpcs://".len()..])
                } else {
                    handle.uri.clone()
                };

                let rt = ::tokio::runtime::Handle::current();

                let ep = ::tonic::transport::Endpoint::from_shared(uri.clone())
                    .map_err(|e| ::anyhow::anyhow!("invalid URI: {}", e))?
                    .connect_timeout(::std::time::Duration::from_secs(5))
                    .timeout(handle.timeout);

                let ep = if uri.starts_with("https://") {
                    ep.tls_config(::tonic::transport::ClientTlsConfig::new().with_native_roots())
                        .map_err(|e| ::anyhow::anyhow!("TLS config error: {}", e))?
                } else {
                    ep
                };

                let channel = ep.connect_lazy();
                let client = #client_ty::new(channel);

                handle.client.set(::std::sync::Arc::new(client))
                    .map_err(|_| ::anyhow::anyhow!("service already connected"))?;
                handle.rt.set(rt)
                    .map_err(|_| ::anyhow::anyhow!("service already connected"))?;

                Ok(::starlark::values::none::NoneType)
            }

            #(#rpc_methods)*
        }

        #[::starlark::starlark_module]
        pub fn #module_ident(globals: &mut ::starlark::environment::GlobalsBuilder) {
            fn #ctor_ident<'v>(
                #[starlark(require = named)] uri: String,
                #[starlark(require = named)] headers: ::starlark::values::Value<'v>,
                #[starlark(require = named, default = 10000)] timeout: u64,
            ) -> ::starlark::Result<#handle_ident> {
                let mut h = Vec::new();
                if let Some(dict) = ::starlark::values::dict::DictRef::from_value(headers) {
                    for (k, v) in dict.iter() {
                        let key = k.unpack_str()
                            .ok_or_else(|| ::anyhow::anyhow!("header key must be a string"))?;
                        let val = v.unpack_str()
                            .ok_or_else(|| ::anyhow::anyhow!("header value must be a string"))?;
                        h.push((key.to_string(), val.to_string()));
                    }
                }
                Ok(#handle_ident {
                    uri,
                    headers: h,
                    timeout: ::std::time::Duration::from_millis(timeout),
                    client: ::std::sync::OnceLock::new(),
                    rt: ::std::sync::OnceLock::new(),
                })
            }
        }

        #input
    };

    Ok(expanded)
}

#[proc_macro_attribute]
pub fn service(
    attr: proc_macro::TokenStream,
    item: proc_macro::TokenStream,
) -> proc_macro::TokenStream {
    try_service(attr.into(), item.into()).unwrap().into()
}

// ---------------- service_server ----------------
//
// Symmetric to `service`/`try_service` above: instead of emitting a Starlark
// client handle that wraps a tonic-generated `*Client<Channel>`, we emit a
// dispatch struct that implements the tonic-generated `*Server` trait by
// invoking Starlark callables stored alongside.
//
// Attribute shape mirrors `service`:
//
// ```ignore
// #[starbuf_derive::service_server(
//     proto_path = "build.bazel.remote.execution.v2.Capabilities",
//     server_trait = "<path::to::*_server::*>",
//     tonic_server = "<path::to::*_server::*Server>",
//     methods(
//         name = "GetCapabilities",
//         method = "get_capabilities",
//         request = "...GetCapabilitiesRequest",
//         response = "...ServerCapabilities",
//         request_streaming = false,
//         response_streaming = false,
//     ),
//     ...
// )]
// pub struct Capabilities;
// ```
//
// Each RPC body runs the stored Starlark callable on a tokio blocking
// worker via a fresh `Evaluator` (`Module::with_temp_heap`), marshalling
// proto<->Starlark at the boundary. Unary and client-streaming methods
// hold a `CancelGuard` across the dispatch so client cancellation is
// observable from handlers; server-streaming methods detect it through
// the response channel instead.

struct ServerRpc {
    name: Ident,
    method: Ident,
    request: Type,
    response: Type,
    request_streaming: bool,
    response_streaming: bool,
}

fn parse_service_server_attr(
    attr: TokenStream,
) -> Result<(String, Type, Type, Vec<ServerRpc>), Error> {
    let args: syn::punctuated::Punctuated<Meta, syn::Token![,]> =
        syn::punctuated::Punctuated::parse_terminated.parse2(attr)?;

    let mut proto_path: Option<String> = None;
    let mut server_trait: Option<Type> = None;
    let mut tonic_server: Option<Type> = None;
    let mut methods: Vec<ServerRpc> = Vec::new();

    for arg in args {
        match arg {
            Meta::NameValue(nv) if nv.path.is_ident("proto_path") => {
                let syn::Expr::Lit(expr_lit) = &nv.value else {
                    bail!("proto_path must be a string literal");
                };
                let Lit::Str(lit) = &expr_lit.lit else {
                    bail!("proto_path must be a string literal");
                };
                proto_path = Some(lit.value());
            }
            Meta::NameValue(nv) if nv.path.is_ident("server_trait") => {
                let syn::Expr::Lit(expr_lit) = &nv.value else {
                    bail!("server_trait must be a string literal type path");
                };
                let Lit::Str(lit) = &expr_lit.lit else {
                    bail!("server_trait must be a string literal type path");
                };
                server_trait = Some(parse_str(&lit.value())?);
            }
            Meta::NameValue(nv) if nv.path.is_ident("tonic_server") => {
                let syn::Expr::Lit(expr_lit) = &nv.value else {
                    bail!("tonic_server must be a string literal type path");
                };
                let Lit::Str(lit) = &expr_lit.lit else {
                    bail!("tonic_server must be a string literal type path");
                };
                tonic_server = Some(parse_str(&lit.value())?);
            }
            Meta::List(list) if list.path.is_ident("methods") => {
                let mut name: Option<Ident> = None;
                let mut method: Option<Ident> = None;
                let mut request: Option<Type> = None;
                let mut response: Option<Type> = None;
                let mut request_streaming = false;
                let mut response_streaming = false;

                let nested: syn::punctuated::Punctuated<Meta, syn::Token![,]> =
                    syn::punctuated::Punctuated::parse_terminated.parse2(list.tokens.clone())?;

                for nested_meta in nested.iter() {
                    match nested_meta {
                        Meta::NameValue(nv) if nv.path.is_ident("name") => {
                            let syn::Expr::Lit(expr_lit) = &nv.value else {
                                bail!("method name must be a string literal");
                            };
                            let Lit::Str(lit) = &expr_lit.lit else {
                                bail!("method name must be a string literal");
                            };
                            name = Some(Ident::new(&lit.value(), lit.span()));
                        }
                        Meta::NameValue(nv) if nv.path.is_ident("method") => {
                            let syn::Expr::Lit(expr_lit) = &nv.value else {
                                bail!("method must be a string literal");
                            };
                            let Lit::Str(lit) = &expr_lit.lit else {
                                bail!("method must be a string literal");
                            };
                            method = Some(Ident::new(&lit.value(), lit.span()));
                        }
                        Meta::NameValue(nv) if nv.path.is_ident("request") => {
                            let syn::Expr::Lit(expr_lit) = &nv.value else {
                                bail!("request must be a string literal type path");
                            };
                            let Lit::Str(lit) = &expr_lit.lit else {
                                bail!("request must be a string literal type path");
                            };
                            request = Some(parse_str(&lit.value())?);
                        }
                        Meta::NameValue(nv) if nv.path.is_ident("response") => {
                            let syn::Expr::Lit(expr_lit) = &nv.value else {
                                bail!("response must be a string literal type path");
                            };
                            let Lit::Str(lit) = &expr_lit.lit else {
                                bail!("response must be a string literal type path");
                            };
                            response = Some(parse_str(&lit.value())?);
                        }
                        Meta::NameValue(nv) if nv.path.is_ident("request_streaming") => {
                            let syn::Expr::Lit(expr_lit) = &nv.value else {
                                bail!("request_streaming must be a bool literal");
                            };
                            let Lit::Bool(lit) = &expr_lit.lit else {
                                bail!("request_streaming must be a bool literal");
                            };
                            request_streaming = lit.value;
                        }
                        Meta::NameValue(nv) if nv.path.is_ident("response_streaming") => {
                            let syn::Expr::Lit(expr_lit) = &nv.value else {
                                bail!("response_streaming must be a bool literal");
                            };
                            let Lit::Bool(lit) = &expr_lit.lit else {
                                bail!("response_streaming must be a bool literal");
                            };
                            response_streaming = lit.value;
                        }
                        _ => {}
                    }
                }
                let Some(name) = name else {
                    bail!("each methods(...) entry must include name");
                };
                let Some(method) = method else {
                    bail!("each methods(...) entry must include method");
                };
                let Some(request) = request else {
                    bail!("each methods(...) entry must include request");
                };
                let Some(response) = response else {
                    bail!("each methods(...) entry must include response");
                };
                if request_streaming && response_streaming {
                    // The trait-method and helper generators each branch
                    // on one flag and would emit mismatched halves for a
                    // bidi method — fail loudly instead.
                    bail!(
                        "service_server: bidirectional streaming is not supported (method {})",
                        name
                    );
                }

                methods.push(ServerRpc {
                    name,
                    method,
                    request,
                    response,
                    request_streaming,
                    response_streaming,
                });
            }
            _ => {}
        }
    }

    let proto_path = proto_path
        .ok_or_else(|| anyhow::anyhow!("service_server attribute requires proto_path = \"...\""))?;
    let server_trait = server_trait.ok_or_else(|| {
        anyhow::anyhow!("service_server attribute requires server_trait = \"...\"")
    })?;
    let tonic_server = tonic_server.ok_or_else(|| {
        anyhow::anyhow!("service_server attribute requires tonic_server = \"...\"")
    })?;
    if methods.is_empty() {
        bail!("service_server attribute requires at least one methods(...) entry");
    }

    Ok((proto_path, server_trait, tonic_server, methods))
}

fn try_service_server(attr: TokenStream, item: TokenStream) -> Result<TokenStream, Error> {
    let (proto_path, server_trait, tonic_server, methods) = parse_service_server_attr(attr)?;

    let input: ItemStruct = syn::parse2(item)?;
    let ident = &input.ident;
    let ident_snake = snake(ident.to_string());

    let dispatch_ident = Ident::new(&format!("{}Dispatch", ident), ident.span());
    let module_ident = Ident::new(&format!("{}_service_module", ident_snake), ident.span());
    let ctor_ident = Ident::new(&format!("{}Service", ident), ident.span());

    // Per-method async fn bodies on the dispatch struct. Each one captures
    // the request metadata, builds the per-RPC context, and delegates the
    // Starlark call-out to the matching `__dispatch_<method>` helper.
    // Unary / client-streaming methods also hold a `CancelGuard` across
    // the await: tonic drops the dispatch future on client cancellation,
    // which flips the context's cancelled flag for the detached handler.
    let trait_methods = methods.iter().map(|m| {
        let rpc_method = &m.method;
        let req_ty = &m.request;
        let resp_ty = &m.response;
        if m.response_streaming {
            // Server-streaming dispatch: trait method delegates to a
            // free-standing helper just like the unary case.
            //
            // Tonic's generated trait declares the associated type as
            // `<MethodName>Stream` (RPC name + "Stream"), e.g.
            // `ReadStream`, `GetTreeStream`. Our impl must use the same
            // name verbatim.
            let stream_ident = Ident::new(&format!("{}Stream", m.name), m.name.span());
            let field_ident = Ident::new(&format!("on_{}", m.method), m.method.span());
            let helper_ident = Ident::new(
                &format!("__dispatch_{}", m.method),
                m.method.span(),
            );
            quote! {
                type #stream_ident = ::tokio_stream::wrappers::ReceiverStream<
                    ::core::result::Result<#resp_ty, ::tonic::Status>
                >;

                async fn #rpc_method(
                    &self,
                    request: ::tonic::Request<#req_ty>,
                ) -> ::core::result::Result<::tonic::Response<Self::#stream_ident>, ::tonic::Status> {
                    let metadata = ::axl_runtime::engine::grpc::context::metadata_pairs(
                        request.metadata(),
                    );
                    let inner = request.into_inner();
                    let on_method = self.#field_ident;
                    // No CancelGuard here: cancellation of a server-stream
                    // surfaces as the receiver side of the channel being
                    // dropped, which `stream.push`/`stream.cancelled()`
                    // detect via `DynSender::receiver_gone`.
                    let rx = Self::#helper_ident(on_method, inner, metadata);
                    ::core::result::Result::Ok(::tonic::Response::new(
                        ::tokio_stream::wrappers::ReceiverStream::new(rx),
                    ))
                }
            }
        } else if m.request_streaming {
            // Client-streaming dispatch: trait method delegates to the
            // helper which builds a Starlark-iterable wrapper around the
            // incoming `tonic::Streaming<Req>`, allocates it as the
            // handler's first arg, and unpacks the handler's response.
            let field_ident = Ident::new(&format!("on_{}", m.method), m.method.span());
            let helper_ident = Ident::new(
                &format!("__dispatch_{}", m.method),
                m.method.span(),
            );
            quote! {
                async fn #rpc_method(
                    &self,
                    request: ::tonic::Request<::tonic::Streaming<#req_ty>>,
                ) -> ::core::result::Result<::tonic::Response<#resp_ty>, ::tonic::Status> {
                    let metadata = ::axl_runtime::engine::grpc::context::metadata_pairs(
                        request.metadata(),
                    );
                    let inner = request.into_inner();
                    let on_method = self.#field_ident;
                    let rpc_inner =
                        ::axl_runtime::engine::grpc::context::RpcContextInner::new(metadata);
                    let guard = ::axl_runtime::engine::grpc::context::CancelGuard::new(
                        ::std::sync::Arc::clone(&rpc_inner),
                    );
                    let resp = Self::#helper_ident(on_method, inner, rpc_inner).await?;
                    guard.disarm();
                    ::core::result::Result::Ok(::tonic::Response::new(resp))
                }
            }
        } else {
            // Unary RPC dispatch: trait method delegates to a free-standing
            // helper function that does the Starlark-from-tokio call-out.
            // Splitting it out keeps the trait impl thin and lets compile
            // errors point at concrete lines (instead of into a macro
            // expansion) for any future tuning of the dispatch body.
            let field_ident = Ident::new(&format!("on_{}", m.method), m.method.span());
            let helper_ident = Ident::new(
                &format!("__dispatch_{}", m.method),
                m.method.span(),
            );
            quote! {
                async fn #rpc_method(
                    &self,
                    request: ::tonic::Request<#req_ty>,
                ) -> ::core::result::Result<::tonic::Response<#resp_ty>, ::tonic::Status> {
                    let metadata = ::axl_runtime::engine::grpc::context::metadata_pairs(
                        request.metadata(),
                    );
                    let inner = request.into_inner();
                    let on_method = self.#field_ident;
                    let rpc_inner =
                        ::axl_runtime::engine::grpc::context::RpcContextInner::new(metadata);
                    let guard = ::axl_runtime::engine::grpc::context::CancelGuard::new(
                        ::std::sync::Arc::clone(&rpc_inner),
                    );
                    let resp = Self::#helper_ident(on_method, inner, rpc_inner).await?;
                    guard.disarm();
                    ::core::result::Result::Ok(::tonic::Response::new(resp))
                }
            }
        }
    });

    // Per-RPC dispatch helpers, emitted as inherent impl methods on the
    // dispatch struct. The trait method delegates to these via
    // `Self::__dispatch_<method>(...)`, which keeps the `async_trait`
    // expansion free of the Starlark plumbing and gives us direct
    // compile-error locations in the helper bodies.
    let helper_methods = methods.iter().filter_map(|m| {
        let rpc_name_str = m.name.to_string();
        let req_ty = &m.request;
        let resp_ty = &m.response;
        let helper_ident = Ident::new(&format!("__dispatch_{}", m.method), m.method.span());
        if m.request_streaming {
            // Client-streaming: handler receives a Starlark iter wrapper
            // around the incoming `tonic::Streaming<Req>` as its first
            // arg, plus the `rpc` value. Per-RPC iter wrapper struct is
            // emitted alongside via `req_stream_types`.
            let req_stream_ident = Ident::new(&format!("__{}ReqStream", m.name), m.name.span());
            return Some(quote! {
                #[allow(non_snake_case)]
                async fn #helper_ident(
                    on_method: ::starlark::values::FrozenValue,
                    inner: ::tonic::Streaming<#req_ty>,
                    rpc_inner: ::std::sync::Arc<
                        ::axl_runtime::engine::grpc::context::RpcContextInner,
                    >,
                ) -> ::core::result::Result<#resp_ty, ::tonic::Status> {
                    let rt = ::tokio::runtime::Handle::current();
                    ::tokio::task::spawn_blocking(move || {
                        #[allow(unused_imports)]
                        use ::starlark::values::ValueLike as _;
                        ::starlark::environment::Module::with_temp_heap(|module| {
                            let mut eval = ::starlark::eval::Evaluator::new(&module);
                            let callable = on_method.to_value();
                            let req_stream_value = eval.heap().alloc(#req_stream_ident {
                                rt: rt.clone(),
                                stream: ::std::cell::RefCell::new(
                                    ::core::option::Option::Some(inner),
                                ),
                                error: ::std::cell::RefCell::new(::core::option::Option::None),
                            });
                            let rpc_value = eval.heap().alloc(
                                ::axl_runtime::engine::grpc::context::GrpcRpcContext::new(
                                    ::std::sync::Arc::clone(&rpc_inner),
                                ),
                            );
                            let result = eval.eval_function(
                                callable,
                                &[req_stream_value, rpc_value],
                                &[],
                            );
                            if let ::core::option::Option::Some(status) =
                                rpc_inner.take_abort()
                            {
                                return ::core::result::Result::Err(status);
                            }
                            let resp_value = result.map_err(|e| {
                                ::tonic::Status::internal(format!(
                                    concat!("handler error in ", #rpc_name_str, ": {}"),
                                    e,
                                ))
                            })?;
                            let resp_ref = resp_value
                                .downcast_ref::<#resp_ty>()
                                .ok_or_else(|| {
                                    ::tonic::Status::internal(format!(
                                        concat!(
                                            "handler for ",
                                            #rpc_name_str,
                                            " returned wrong type: got {}",
                                        ),
                                        resp_value.get_type(),
                                    ))
                                })?;
                            ::core::result::Result::Ok(resp_ref.clone())
                        })
                    })
                    .await
                    .map_err(|e| ::tonic::Status::internal(format!(
                        concat!("handler task panicked for ", #rpc_name_str, ": {}"),
                        e,
                    )))?
                }
            });
        }
        if m.response_streaming {
            // Server-streaming dispatch helper. The per-RPC `DynSender`
            // impl (with the concrete response type baked in) is emitted
            // alongside via the `sender_impls` collection below.
            let sender_ident = Ident::new(&format!("__{}Sender", m.name), m.name.span());
            return Some(quote! {
                #[allow(non_snake_case)]
                fn #helper_ident(
                    on_method: ::starlark::values::FrozenValue,
                    inner: #req_ty,
                    metadata: ::std::vec::Vec<(::std::string::String, ::std::string::String)>,
                ) -> ::tokio::sync::mpsc::Receiver<
                    ::core::result::Result<#resp_ty, ::tonic::Status>
                > {
                    // 128-message buffer: a soft cap. `stream.push` from
                    // Starlark blocks via `blocking_send` once full —
                    // backpressure pushes back to the producer rather
                    // than memory-bombing the server.
                    let (tx, rx) = ::tokio::sync::mpsc::channel::<
                        ::core::result::Result<#resp_ty, ::tonic::Status>
                    >(128);
                    let sender: ::std::sync::Arc<dyn ::axl_runtime::engine::grpc::DynSender> =
                        ::std::sync::Arc::new(#sender_ident {
                            tx: ::std::sync::Mutex::new(::core::option::Option::Some(tx)),
                        });

                    let sender_for_handler = ::std::sync::Arc::clone(&sender);
                    ::tokio::task::spawn_blocking(move || {
                        let rpc_inner =
                            ::axl_runtime::engine::grpc::context::RpcContextInner::new(metadata);
                        let close_on_exit = ::std::sync::Arc::clone(&sender_for_handler);
                        let outcome: ::core::result::Result<(), ::tonic::Status> =
                            ::starlark::environment::Module::with_temp_heap(|module| {
                                let mut eval = ::starlark::eval::Evaluator::new(&module);
                                let callable = on_method.to_value();
                                let req_value = eval.heap().alloc(inner);
                                let stream_value = eval.heap().alloc(
                                    ::axl_runtime::engine::grpc::GrpcStream::new(
                                        ::std::sync::Arc::clone(&sender_for_handler),
                                        ::std::sync::Arc::clone(&rpc_inner),
                                    ),
                                );
                                let rpc_value = eval.heap().alloc(
                                    ::axl_runtime::engine::grpc::context::GrpcRpcContext::new(
                                        ::std::sync::Arc::clone(&rpc_inner),
                                    ),
                                );
                                let result = eval.eval_function(
                                    callable,
                                    &[req_value, stream_value, rpc_value],
                                    &[],
                                );
                                if let ::core::option::Option::Some(status) =
                                    rpc_inner.take_abort()
                                {
                                    return ::core::result::Result::Err(status);
                                }
                                result.map(|_| ()).map_err(|e| {
                                    ::tonic::Status::internal(format!(
                                        concat!("handler error in ", #rpc_name_str, ": {}"),
                                        e,
                                    ))
                                })
                            });
                        if let ::core::result::Result::Err(status) = outcome {
                            close_on_exit.close(::core::option::Option::Some(status));
                        }
                        // Success path: do NOT close. Long-running streams
                        // need the channel open. If the handler stashed
                        // the stream and forgot to call complete(), the
                        // client will hang until server shutdown — that's
                        // an .axl user bug, not something we paper over.
                    });

                    rx
                }
            });
        }
        Some(quote! {
            #[allow(non_snake_case)]
            async fn #helper_ident(
                on_method: ::starlark::values::FrozenValue,
                inner: #req_ty,
                rpc_inner: ::std::sync::Arc<
                    ::axl_runtime::engine::grpc::context::RpcContextInner,
                >,
            ) -> ::core::result::Result<#resp_ty, ::tonic::Status> {
                // `downcast_ref` / `get_type` come from the `ValueLike`
                // trait; pulling it in here keeps the macro's emission
                // self-contained instead of leaking a `use` into the
                // caller's scope.
                #[allow(unused_imports)]
                use ::starlark::values::ValueLike as _;
                ::tokio::task::spawn_blocking(move || {
                    ::starlark::environment::Module::with_temp_heap(|module| {
                        let mut eval = ::starlark::eval::Evaluator::new(&module);
                        let callable = on_method.to_value();
                        let req_value = eval.heap().alloc(inner);
                        let rpc_value = eval.heap().alloc(
                            ::axl_runtime::engine::grpc::context::GrpcRpcContext::new(
                                ::std::sync::Arc::clone(&rpc_inner),
                            ),
                        );
                        let result = eval.eval_function(
                            callable,
                            &[req_value, rpc_value],
                            &[],
                        );
                        // `rpc.abort(...)` is a side-effect, not a raise —
                        // pick up the recorded status here. If the handler
                        // also returned a value, the abort wins (any return
                        // is treated as garbage post-abort).
                        if let Some(status) = rpc_inner.take_abort() {
                            return Err(status);
                        }
                        let resp_value = result.map_err(|e| {
                            ::tonic::Status::internal(format!(
                                concat!("handler error in ", #rpc_name_str, ": {}"),
                                e,
                            ))
                        })?;
                        let resp_ref = resp_value
                            .downcast_ref::<#resp_ty>()
                            .ok_or_else(|| {
                                ::tonic::Status::internal(format!(
                                    concat!(
                                        "handler for ",
                                        #rpc_name_str,
                                        " returned wrong type: got {}",
                                    ),
                                    resp_value.get_type(),
                                ))
                            })?;
                        Ok(resp_ref.clone())
                    })
                })
                .await
                .map_err(|e| ::tonic::Status::internal(format!(
                    concat!("handler task panicked for ", #rpc_name_str, ": {}"),
                    e,
                )))?
            }
        })
    });

    // Per-RPC `DynSender` impls for server-streaming methods. Each one
    // bakes in the concrete response type so `stream.push` can downcast
    // and forward without any generic plumbing on the Starlark side.
    // Emitted as top-level items alongside the dispatch struct.
    // Per-RPC `__<Name>ReqStream` types for client-streaming methods.
    // Each one wraps the incoming `tonic::Streaming<Req>` with a
    // Starlark iter impl that blocks on `Handle::block_on(stream.message())`
    // for each call to `iter_next`, and an `error()` method for the status
    // the stream ended on. Mirrors the client-side stream wrapper emitted
    // by `try_service`.
    let req_stream_types = methods.iter().filter_map(|m| {
        if !m.request_streaming {
            return None;
        }
        let req_ty = &m.request;
        let req_stream_ident = Ident::new(&format!("__{}ReqStream", m.name), m.name.span());
        let req_stream_starlark_type = format!("{}.req_stream", snake(m.name.to_string()),);
        let req_stream_methods_ident = Ident::new(
            &format!("__{}_req_stream_methods", snake(m.name.to_string())),
            m.name.span(),
        );
        Some(quote! {
            #[allow(non_camel_case_types, non_snake_case)]
            #[derive(
                Debug,
                ::allocative::Allocative,
                ::starlark::values::NoSerialize,
                ::starlark::values::ProvidesStaticType,
                ::starlark::values::Trace,
            )]
            pub struct #req_stream_ident {
                #[allocative(skip)]
                pub rt: ::tokio::runtime::Handle,
                #[allocative(skip)]
                pub stream: ::std::cell::RefCell<
                    ::core::option::Option<::tonic::Streaming<#req_ty>>
                >,
                #[allocative(skip)]
                pub error: ::std::cell::RefCell<
                    ::core::option::Option<::axl_runtime::engine::grpc::GrpcStatus>
                >,
            }

            impl ::std::fmt::Display for #req_stream_ident {
                fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                    write!(f, stringify!(#req_stream_ident))
                }
            }

            impl<'v> ::starlark::values::AllocValue<'v> for #req_stream_ident {
                fn alloc_value(
                    self,
                    heap: ::starlark::values::Heap<'v>,
                ) -> ::starlark::values::Value<'v> {
                    heap.alloc_complex_no_freeze(self)
                }
            }

            #[::starlark::starlark_module]
            fn #req_stream_methods_ident(registry: &mut ::starlark::environment::MethodsBuilder) {
                /// Returns the `grpc.Status` (`code`, `message`) the request
                /// stream ended on: `CANCELLED` when the client went away,
                /// `UNAVAILABLE`, `UNKNOWN` and the like for a broken
                /// connection. Returns `None` while the stream is open and
                /// after the client ended it normally, so check it once
                /// iteration stops before treating what arrived as complete.
                fn error<'v>(
                    this: ::starlark::values::Value<'v>,
                ) -> ::anyhow::Result<
                    ::starlark::values::none::NoneOr<::axl_runtime::engine::grpc::GrpcStatus>
                > {
                    use ::starlark::values::ValueLike;
                    use ::starlark::StarlarkResultExt;
                    let this = this.downcast_ref_err::<#req_stream_ident>().into_anyhow_result()?;
                    ::core::result::Result::Ok(::starlark::values::none::NoneOr::from_option(
                        this.error.borrow().clone(),
                    ))
                }
            }

            #[::starlark::values::starlark_value(type = #req_stream_starlark_type)]
            impl<'v> ::starlark::values::StarlarkValue<'v> for #req_stream_ident {
                fn get_methods() -> ::core::option::Option<&'static ::starlark::environment::Methods> {
                    static RES: ::starlark::environment::MethodsStatic =
                        ::starlark::environment::MethodsStatic::new(
                            stringify!(#req_stream_methods_ident),
                            #req_stream_methods_ident,
                        );
                    ::core::option::Option::Some(RES.methods())
                }

                unsafe fn iterate(
                    &self,
                    me: ::starlark::values::Value<'v>,
                    _heap: ::starlark::values::Heap<'v>,
                ) -> ::starlark::Result<::starlark::values::Value<'v>> {
                    ::core::result::Result::Ok(me)
                }

                unsafe fn iter_next(
                    &self,
                    _index: usize,
                    heap: ::starlark::values::Heap<'v>,
                ) -> ::core::option::Option<::starlark::values::Value<'v>> {
                    use ::starlark::values::AllocValue;
                    let mut stream_opt = self.stream.borrow_mut();
                    let stream = stream_opt.as_mut()?;
                    match self.rt.block_on(stream.message()) {
                        ::core::result::Result::Ok(::core::option::Option::Some(msg)) => {
                            ::core::option::Option::Some(msg.alloc_value(heap))
                        }
                        ::core::result::Result::Ok(::core::option::Option::None) => {
                            *stream_opt = ::core::option::Option::None;
                            ::core::option::Option::None
                        }
                        ::core::result::Result::Err(status) => {
                            *stream_opt = ::core::option::Option::None;
                            *self.error.borrow_mut() = ::core::option::Option::Some(
                                ::axl_runtime::engine::grpc::GrpcStatus::new(
                                    status.code() as i32,
                                    status.message(),
                                ),
                            );
                            ::core::option::Option::None
                        }
                    }
                }

                unsafe fn iter_stop(&self) {}
            }
        })
    });

    let sender_impls = methods.iter().filter_map(|m| {
        if !m.response_streaming {
            return None;
        }
        let resp_ty = &m.response;
        let sender_ident = Ident::new(&format!("__{}Sender", m.name), m.name.span());
        let resp_type_name_lit = m.response.to_token_stream().to_string();
        Some(quote! {
            #[allow(non_camel_case_types, non_snake_case)]
            #[derive(Debug)]
            pub struct #sender_ident {
                pub tx: ::std::sync::Mutex<::core::option::Option<
                    ::tokio::sync::mpsc::Sender<
                        ::core::result::Result<#resp_ty, ::tonic::Status>
                    >
                >>,
            }

            impl ::axl_runtime::engine::grpc::DynSender for #sender_ident {
                fn send_value(
                    &self,
                    value: ::starlark::values::Value<'_>,
                ) -> ::anyhow::Result<bool> {
                    #[allow(unused_imports)]
                    use ::starlark::values::ValueLike as _;
                    let msg = value
                        .downcast_ref::<#resp_ty>()
                        .ok_or_else(|| ::anyhow::anyhow!(
                            "stream.push: expected {}, got {}",
                            #resp_type_name_lit,
                            value.get_type(),
                        ))?
                        .clone();
                    let tx_opt = self.tx.lock().unwrap();
                    let ::core::option::Option::Some(tx) = tx_opt.as_ref() else {
                        return ::core::result::Result::Err(::anyhow::anyhow!(
                            "stream.push: stream already closed",
                        ));
                    };
                    // `blocking_send` parks the calling thread (a tokio
                    // blocking worker) until the channel accepts. On
                    // client cancellation the receiver is dropped and
                    // this returns Err — report it as `false` (dropped)
                    // so the caller can flip the rpc's cancelled flag.
                    match tx.blocking_send(::core::result::Result::Ok(msg)) {
                        ::core::result::Result::Ok(()) => ::core::result::Result::Ok(true),
                        ::core::result::Result::Err(_) => ::core::result::Result::Ok(false),
                    }
                }

                fn close(&self, status: ::core::option::Option<::tonic::Status>) {
                    let tx = self.tx.lock().unwrap().take();
                    if let ::core::option::Option::Some(tx) = tx {
                        if let ::core::option::Option::Some(s) = status {
                            // `blocking_send` is OK to call from a sync
                            // context; the message is the final trailing
                            // status, after which dropping `tx` closes
                            // the stream.
                            let _ = tx.blocking_send(::core::result::Result::Err(s));
                        }
                        // Drop the sender — receiver sees the close.
                        drop(tx);
                    }
                }

                fn is_closed(&self) -> bool {
                    self.tx.lock().unwrap().is_none()
                }

                fn receiver_gone(&self) -> bool {
                    self.tx
                        .lock()
                        .unwrap()
                        .as_ref()
                        .is_some_and(|tx| tx.is_closed())
                }

                fn response_type_name(&self) -> &'static str {
                    #resp_type_name_lit
                }
            }
        })
    });

    // Constructor parameter list — one named callable per RPC.
    let ctor_params = methods.iter().map(|m| {
        let on_ident = Ident::new(&format!("on_{}", m.method), m.method.span());
        quote! {
            #[starlark(require = named)] #on_ident: ::starlark::values::Value<'v>
        }
    });

    let ctor_freezes = methods.iter().map(|m| {
        let on_ident = Ident::new(&format!("on_{}", m.method), m.method.span());
        let frozen_ident = Ident::new(&format!("frozen_{}", m.method), m.method.span());
        let what = format!("{ctor_ident}: `{on_ident}`");
        quote! {
            let #frozen_ident = ::axl_runtime::engine::frozen_handler::require_frozen_handler(
                #what,
                #on_ident,
            )?;
        }
    });

    let dispatch_fields = methods.iter().map(|m| {
        let frozen_ident = Ident::new(&format!("frozen_{}", m.method), m.method.span());
        let field_ident = Ident::new(&format!("on_{}", m.method), m.method.span());
        quote! {
            #field_ident: #frozen_ident,
        }
    });

    let dispatch_field_decls = methods.iter().map(|m| {
        let field_ident = Ident::new(&format!("on_{}", m.method), m.method.span());
        quote! {
            #[allow(dead_code)]
            pub #field_ident: ::starlark::values::FrozenValue,
        }
    });

    let expanded = quote! {
        // Dispatch struct: holds one frozen Starlark callable per RPC.
        // The `__dispatch_*` helpers re-enter Starlark from tonic's tokio
        // tasks via `spawn_blocking` + a fresh Evaluator.
        #[derive(Clone)]
        pub struct #dispatch_ident {
            #(#dispatch_field_decls)*
        }

        impl ::std::fmt::Debug for #dispatch_ident {
            fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                f.debug_struct(stringify!(#dispatch_ident)).finish_non_exhaustive()
            }
        }

        // Per-RPC dispatch helpers used by the trait impl below. Split out
        // so compile errors in the dispatch body don't get buried under
        // `async_trait`'s expansion.
        impl #dispatch_ident {
            #(#helper_methods)*
        }

        // Per-RPC `DynSender` impls — one struct + trait impl per
        // server-streaming RPC. Top-level items because the trait impl
        // can't live inside an inherent `impl Dispatch` block.
        #(#sender_impls)*

        // Per-RPC request-stream Starlark wrappers for client-streaming
        // RPCs. Same reasoning as `sender_impls` — top-level items.
        #(#req_stream_types)*

        #[::tonic::async_trait]
        impl #server_trait for #dispatch_ident {
            #(#trait_methods)*
        }

        impl ::axl_runtime::engine::grpc::ServiceHandle for #dispatch_ident {
            fn proto_service_name(&self) -> &'static str {
                #proto_path
            }

            fn install(
                &self,
                routes: ::tonic::service::Routes,
            ) -> ::tonic::service::Routes {
                routes.add_service(#tonic_server::new(self.clone()))
            }
        }

        // Starlark constructor exposed to .axl as `<Name>Service`. Takes
        // one named callable per RPC, each already frozen (see
        // `axl_runtime::engine::frozen_handler`), and returns a
        // `GrpcService` wrapping the dispatch struct.
        #[::starlark::starlark_module]
        pub fn #module_ident(globals: &mut ::starlark::environment::GlobalsBuilder) {
            fn #ctor_ident<'v>(
                #(#ctor_params,)*
            ) -> ::anyhow::Result<::axl_runtime::engine::grpc::GrpcService> {
                #(#ctor_freezes)*
                let dispatch = #dispatch_ident {
                    #(#dispatch_fields)*
                };
                Ok(::axl_runtime::engine::grpc::GrpcService::new(
                    ::std::sync::Arc::new(dispatch),
                ))
            }
        }

        #input
    };

    Ok(expanded)
}

#[proc_macro_attribute]
pub fn service_server(
    attr: proc_macro::TokenStream,
    item: proc_macro::TokenStream,
) -> proc_macro::TokenStream {
    try_service_server(attr.into(), item.into()).unwrap().into()
}

#[cfg(test)]
mod tests {
    use super::*;
    // #[test]
    // fn try_types_test() {
    //     let output = try_types(quote! {
    //         pub mod build_event_stream {

    //             pub struct BuildEvent {}

    //             pub mod build_event_id {
    //                 pub struct UnknownBuildEventId {}
    //                 pub struct UnknownBuildEventId2 {}
    //                 pub enum ExecutionInfo {}
    //             }

    //             pub mod test_result {
    //                 pub struct ExecutionInfo {}
    //                 pub enum Ignore {}
    //             }

    //         }
    //     });
    //     let out = output.unwrap().to_string();
    //     eprintln!("{}", out);
    //     let file = syn::parse_file(out.as_str()).unwrap();
    //     eprintln!("{}", prettyplease::unparse(&file));
    //     assert!(false);
    // }

    // #[test]
    // fn try_oneof_test() {
    //     let output = try_oneof(quote! {
    //         pub enum File {
    //             #[prost(string, tag = "2")]
    //             Uri(::prost::alloc::string::String),
    //             #[prost(bytes, tag = "3")]
    //             Contents(::prost::alloc::vec::Vec<u8>),
    //             #[prost(string, tag = "7")]
    //             SymlinkTargetPath(::prost::alloc::string::String),
    //         }
    //     });
    //     let file = syn::parse_file(output.unwrap().to_string().as_str()).unwrap();
    //     eprintln!("{}", prettyplease::unparse(&file));
    //     assert!(false);
    // }

    // #[test]
    // fn try_oneof_with_bytes() {
    //     let output = try_oneof(quote! {
    //         pub enum ReplacementValue {
    //             #[prost(string, tag = "3")]
    //             NewValue(::prost::alloc::string::String),
    //             #[prost(message, tag = "4")]
    //             UseDefault(super::UseDefault),
    //         }
    //     });
    //     let file = syn::parse_file(output.unwrap().to_string().as_str()).unwrap();
    //     eprintln!("{}", prettyplease::unparse(&file));
    //     assert!(false);
    // }

    // #[test]
    // fn try_enum_test() {
    //     let output = try_enumeration(quote! {
    //         #[derive(::prost::Enumeration)]
    //         #[repr(i32)]
    //         pub enum AbortReason {
    //             Unknown = 0,
    //             UserInterrupted = 1,
    //             NoAnalyze = 8,
    //             NoBuild = 9,
    //             TimeOut = 2,
    //             RemoteEnvironmentFailure = 3,
    //             Internal = 4,
    //             LoadingFailure = 5,
    //             AnalysisFailure = 6,
    //             Skipped = 7,
    //             Incomplete = 10,
    //             OutOfMemory = 11,
    //         }
    //     });

    //     let file = syn::parse_file(output.unwrap().to_string().as_str()).unwrap();
    //     //eprintln!("{}", prettyplease::unparse(&file));
    //     assert!(false);
    // }

    // #[test]
    // fn try_enum_test() {
    //     let output = try_enumeration(quote! {
    //         #[derive(
    //             Clone,
    //             Copy,
    //             Debug,
    //             PartialEq,
    //             Eq,
    //             Hash,
    //             PartialOrd,
    //             Ord,
    //             ::prost::Enumeration
    //         )]
    //         #[repr(i32)]
    //         pub enum SymlinkBehavior {
    //             Copy = 1,
    //             Dereference = 2,
    //         }
    //     });

    //     let file = syn::parse_file(output.unwrap().to_string().as_str()).unwrap();
    //     eprintln!("{}", prettyplease::unparse(&file));
    //     assert!(false);
    // }

    // Debug aid: dumps the prettified macro expansion and then fails so
    // the output is visible. Ignored by default — run with
    // `cargo test -p starbuf-derive -- --ignored try_message_test`.
    #[test]
    #[ignore = "debug expansion dump; always fails by design"]
    fn try_message_test() {
        let output = try_message(quote! {
            pub struct TargetMetrics {
                /// DEPRECATED
                /// No longer populated. It never measured what it was supposed to (targets
                /// loaded): it counted targets that were analyzed even if the underlying
                /// package had not changed.
                /// TODO(janakr): rename and remove.
                #[deprecated]
                #[prost(int64, tag = "1")]
                #[starbuf(
                    path = "build_event_stream.BuildMetrics.TargetMetrics.targets_loaded",
                    return_expr = "::starlark::values::none::NoneOr::from_option(this.id.as_ref().map(|id| id.id.clone().unwrap()))",
                    return_type = "::starlark::values::none::NoneOr<build_event_id::Id>"
                )]
                pub targets_loaded: i64,
                /// Number of targets/aspects configured during this build. Does not include
                /// targets/aspects that were configured on prior builds on this server and
                /// were cached. See BuildGraphMetrics below if you need that.
                #[prost(int64, tag = "2")]
                #[starbuf(
                    path = "build_event_stream.BuildMetrics.TargetMetrics.targets_configured"
                )]
                pub targets_configured: i64,
                /// Number of configured targets analyzed during this build. Does not include
                /// aspects. Used mainly to allow consumers of targets_configured, which used
                /// to not include aspects, to normalize across the Blaze release that
                /// switched targets_configured to include aspects.
                #[prost(int64, tag = "3")]
                #[starbuf(
                    path = "build_event_stream.BuildMetrics.TargetMetrics.targets_configured_not_including_aspects"
                )]
                pub targets_configured_not_including_aspects: i64,
            }
        });
        let out = output.unwrap().to_string();

        let file = syn::parse_file(out.as_str()).unwrap();
        eprintln!("{}", prettyplease::unparse(&file));
        assert!(false);
    }

    // #[test]
    // fn try_message_test_complex() {
    //     let output = try_message(quote! {
    //         #[display("ActionGraphContainer")]
    //         #[derive(Clone, PartialEq, ::prost::Message)]
    //         pub struct ActionGraphContainer {
    //             #[prost(message, repeated, tag = "1")]
    //             pub artifacts: ::prost::alloc::vec::Vec<Artifact>,
    //             #[prost(message, repeated, tag = "2")]
    //             pub actions: ::prost::alloc::vec::Vec<Action>,
    //             #[prost(message, repeated, tag = "3")]
    //             pub targets: ::prost::alloc::vec::Vec<Target>,
    //             #[prost(message, repeated, tag = "4")]
    //             pub dep_set_of_files: ::prost::alloc::vec::Vec<DepSetOfFiles>,
    //             #[prost(message, repeated, tag = "5")]
    //             pub configuration: ::prost::alloc::vec::Vec<Configuration>,
    //             #[prost(message, repeated, tag = "6")]
    //             pub aspect_descriptors: ::prost::alloc::vec::Vec<AspectDescriptor>,
    //             #[prost(message, repeated, tag = "7")]
    //             pub rule_classes: ::prost::alloc::vec::Vec<RuleClass>,
    //             #[prost(message, repeated, tag = "8")]
    //             pub path_fragments: ::prost::alloc::vec::Vec<PathFragment>,
    //         }
    //     });
    //     let out = output.unwrap().to_string();
    //     eprintln!("{}", out);
    //     let file = syn::parse_file(out.as_str()).unwrap();
    //     eprintln!("{}", prettyplease::unparse(&file));
    //     assert!(false);
    // }

    // #[test]
    // fn try_message_test_complex() {
    //     let output = try_message(quote! {
    //         #[display("WorkerMetrics")]
    //         #[derive(Clone, PartialEq, ::prost::Message)]
    //         pub struct WorkerMetrics {
    //             #[deprecated]
    //             #[prost(int32, tag = "1")]
    //             pub worker_id: i32,
    //             #[prost(uint32, repeated, tag = "8")]
    //             pub worker_ids: ::prost::alloc::vec::Vec<u32>,
    //             #[prost(uint32, tag = "2")]
    //             pub process_id: u32,
    //             #[prost(string, tag = "3")]
    //             pub mnemonic: ::prost::alloc::string::String,
    //             #[prost(bool, tag = "4")]
    //             pub is_multiplex: bool,
    //             #[prost(bool, tag = "5")]
    //             pub is_sandbox: bool,
    //             #[prost(bool, tag = "6")]
    //             pub is_measurable: bool,
    //             #[prost(int64, tag = "9")]
    //             pub worker_key_hash: i64,
    //             #[prost(enumeration = "worker_metrics::WorkerStatus", tag = "10")]
    //             pub worker_status: i32,
    //             #[prost(
    //                 enumeration = "super::super::failure_details::worker::Code",
    //                 optional,
    //                 tag = "12"
    //             )]
    //             pub code: ::core::option::Option<i32>,
    //             #[prost(int64, tag = "11")]
    //             pub actions_executed: i64,
    //             #[prost(int64, tag = "13")]
    //             pub prior_actions_executed: i64,
    //             #[prost(message, repeated, tag = "7")]
    //             pub worker_stats: ::prost::alloc::vec::Vec<worker_metrics::WorkerStats>,
    //         }
    //     });
    //     let out = output.unwrap().to_string();
    //     eprintln!("{}", out);
    //     let file = syn::parse_file(out.as_str()).unwrap();
    //     eprintln!("{}", prettyplease::unparse(&file));
    //     assert!(false);
    // }

    // #[test]
    // fn try_message_test_complex() {
    //     let output = try_message(quote! {
    //         #[display("BuildMetadata")]
    //         #[derive(Clone, PartialEq, ::prost::Message)]
    //         pub struct BuildMetadata {
    //             #[prost(map = "string, string", tag = "1")]
    //             pub metadata: ::std::collections::HashMap<
    //                 ::prost::alloc::string::String,
    //                 ::prost::alloc::string::String,
    //             >,
    //         }
    //     });
    //     let out = output.unwrap().to_string();
    //     eprintln!("{}", out);
    //     let file = syn::parse_file(out.as_str()).unwrap();
    //     eprintln!("{}", prettyplease::unparse(&file));
    //     assert!(false);
    // }
}
