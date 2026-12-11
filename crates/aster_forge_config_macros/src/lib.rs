//! Derive macros for configuration section validation.

#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::unreachable,
        clippy::expect_used,
        clippy::panic,
        clippy::unimplemented,
        clippy::todo
    )
)]

extern crate proc_macro;

use proc_macro::TokenStream;
use proc_macro_crate::{FoundCrate, crate_name};
use quote::quote;
use syn::{Data, DeriveInput, Fields, parse_macro_input, parse_quote};

/// Implements `aster_forge_config::ValidatableConfig` for a struct with named fields: every
/// field's `validate()` in declaration order, then the cross-section rules of the function named
/// by `#[validate_config(cross_section = path::to::rules)]` (`fn(&Self) -> Result<()>`), if any.
#[proc_macro_derive(ValidateConfig, attributes(validate_config))]
pub fn validate_config(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    match expand(input) {
        Ok(expanded) => expanded.into(),
        Err(error) => error.to_compile_error().into(),
    }
}

/// The `ValidatableConfig` implementation for `input`.
fn expand(input: DeriveInput) -> syn::Result<proc_macro2::TokenStream> {
    let name = input.ident;
    let mut generics = input.generics;
    let config_crate = match crate_name("aster_forge_config") {
        Ok(FoundCrate::Itself) => quote!(::aster_forge_config),
        Ok(FoundCrate::Name(found)) => {
            let ident = syn::Ident::new(&found, proc_macro2::Span::call_site());
            quote!(::#ident)
        }
        Err(error) => return Err(syn::Error::new(name.span(), error)),
    };
    let cross_section = cross_section(&input.attrs)?;
    let fields = match input.data {
        Data::Struct(data) => match data.fields {
            Fields::Named(fields) => fields.named,
            Fields::Unnamed(_) | Fields::Unit => {
                return Err(syn::Error::new_spanned(
                    name,
                    "ValidateConfig requires a struct with named fields",
                ));
            }
        },
        Data::Enum(_) | Data::Union(_) => {
            return Err(syn::Error::new_spanned(
                name,
                "ValidateConfig requires a struct",
            ));
        }
    };
    let names = fields
        .iter()
        .filter_map(|field| field.ident.as_ref())
        .collect::<Vec<_>>();
    for field in &fields {
        let ty = &field.ty;
        generics
            .make_where_clause()
            .predicates
            .push(parse_quote!(#ty: #config_crate::ValidatableConfig));
    }
    let cross_section = cross_section.map_or_else(|| quote!(Ok(())), |rules| quote!(#rules(self)));
    let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();
    Ok(quote! {
        impl #impl_generics #config_crate::ValidatableConfig for #name #ty_generics #where_clause {
            fn validate(&self) -> #config_crate::Result<()> {
                #(
                    #config_crate::ValidatableConfig::validate(&self.#names)?;
                )*
                #cross_section
            }
        }
    })
}

/// The function `#[validate_config(cross_section = path)]` names, if the struct has one.
fn cross_section(attrs: &[syn::Attribute]) -> syn::Result<Option<syn::Path>> {
    let mut rules = None;
    for attr in attrs
        .iter()
        .filter(|attr| attr.path().is_ident("validate_config"))
    {
        attr.parse_nested_meta(|meta| {
            if !meta.path.is_ident("cross_section") {
                return Err(meta.error("expected `cross_section = path::to::rules`"));
            }
            if rules.is_some() {
                return Err(meta.error("`cross_section` is given twice"));
            }
            rules = Some(meta.value()?.parse::<syn::Path>()?);
            Ok(())
        })?;
    }
    Ok(rules)
}
