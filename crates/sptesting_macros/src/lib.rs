//! Procedural macros of `sptesting`. Use them through the `sptesting` crate, which re-exports
//! them.

use chrono::NaiveDate;
use proc_macro::TokenStream;
use proc_macro2::Span;
use quote::quote;
use syn::parse::{Parse, ParseStream};
use syn::spanned::Spanned;
use syn::{Error, FnArg, Ident, ItemFn, LitInt, LitStr, Token, parse_macro_input};

/// Tokio runtime flavor of the generated test.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Flavor {
    CurrentThread,
    MultiThread,
}

/// Arguments of the macro: `"scenario"`, then any of `today = "YYYY-MM-DD"`, `mut`,
/// `flavor = "…"` and `worker_threads = N`.
struct ScenarioArgs {
    scenario: LitStr,
    today: Option<LitStr>,
    mutable: bool,
    flavor: Flavor,
    worker_threads: Option<LitInt>,
}

impl Parse for ScenarioArgs {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let scenario: LitStr = input.parse()?;
        if scenario.value().is_empty() {
            return Err(Error::new(
                scenario.span(),
                "the scenario id must not be empty",
            ));
        }
        let mut today = None;
        let mut mutable = false;
        let mut flavor: Option<Flavor> = None;
        let mut worker_threads: Option<LitInt> = None;
        while !input.is_empty() {
            input.parse::<Token![,]>()?;
            if input.is_empty() {
                break;
            }
            if input.peek(Token![mut]) {
                let token = input.parse::<Token![mut]>()?;
                if mutable {
                    return Err(Error::new(token.span(), "`mut` is given twice"));
                }
                mutable = true;
                continue;
            }
            let name: Ident = input.parse()?;
            input.parse::<Token![=]>()?;
            if name == "flavor" {
                let value: LitStr = input.parse()?;
                let parsed = match value.value().as_str() {
                    "current_thread" => Flavor::CurrentThread,
                    "multi_thread" => Flavor::MultiThread,
                    _ => {
                        return Err(Error::new(
                            value.span(),
                            "`flavor` must be \"current_thread\" or \"multi_thread\"",
                        ));
                    }
                };
                if flavor.replace(parsed).is_some() {
                    return Err(Error::new(name.span(), "`flavor` is given twice"));
                }
                continue;
            }
            if name == "worker_threads" {
                let value: LitInt = input.parse()?;
                if value
                    .base10_parse::<usize>()
                    .map_or(true, |count| count == 0)
                {
                    return Err(Error::new(
                        value.span(),
                        "`worker_threads` must be a positive integer",
                    ));
                }
                if worker_threads.replace(value).is_some() {
                    return Err(Error::new(name.span(), "`worker_threads` is given twice"));
                }
                continue;
            }
            if name != "today" {
                return Err(Error::new(
                    name.span(),
                    "unknown argument: expected `today = \"YYYY-MM-DD\"`, `mut`, \
                     `flavor = \"multi_thread\"` or `worker_threads = N`",
                ));
            }
            let value: LitStr = input.parse()?;
            if NaiveDate::parse_from_str(&value.value(), "%Y-%m-%d").is_err() {
                return Err(Error::new(
                    value.span(),
                    "`today` must be a date formatted as YYYY-MM-DD",
                ));
            }
            if today.replace(value).is_some() {
                return Err(Error::new(name.span(), "`today` is given twice"));
            }
        }
        let flavor = flavor.unwrap_or(Flavor::CurrentThread);
        if let Some(count) = &worker_threads
            && flavor != Flavor::MultiThread
        {
            return Err(Error::new(
                count.span(),
                "`worker_threads` requires `flavor = \"multi_thread\"`",
            ));
        }
        Ok(Self {
            scenario,
            today,
            mutable,
            flavor,
            worker_threads,
        })
    }
}

/// Turns `async fn test(ctx: ScenarioContext) { … }` into a `#[tokio::test]` that prepares the
/// requested scenario.
///
/// The test returns either `()` or `Result<(), E>` where `E: Debug`: an `Err` fails the test
/// with the `Debug` rendering of the error, which lets the body use `?`.
///
/// Arguments, after the scenario id: `today = "YYYY-MM-DD"`, `mut`, `flavor = "current_thread"`
/// (default) or `flavor = "multi_thread"`, and `worker_threads = N` (only with
/// `flavor = "multi_thread"`). Each one may be given once.
///
/// The macro rejects at compile time an unknown argument, an argument given twice, a `flavor`
/// other than `"current_thread"` / `"multi_thread"`, a `worker_threads` that is not a positive
/// integer, and a `worker_threads` without `flavor = "multi_thread"`.
///
/// ```ignore
/// #[scenario("library/arrival", today = "2026-03-01")]
/// async fn reads(ctx: ScenarioContext) -> Result<(), sqlx::Error> { … }
///
/// #[scenario("library", mut)]
/// async fn writes(ctx: ScenarioContext) { … }
///
/// #[scenario("library", flavor = "multi_thread", worker_threads = 2)]
/// async fn blocks_in_place(ctx: ScenarioContext) { … }
/// ```
#[proc_macro_attribute]
pub fn scenario(args: TokenStream, item: TokenStream) -> TokenStream {
    let args = parse_macro_input!(args as ScenarioArgs);
    let function = parse_macro_input!(item as ItemFn);
    match expand(args, function) {
        Ok(tokens) => tokens.into(),
        Err(error) => error.to_compile_error().into(),
    }
}

fn expand(args: ScenarioArgs, function: ItemFn) -> syn::Result<proc_macro2::TokenStream> {
    let signature = &function.sig;
    if signature.asyncness.is_none() {
        return Err(Error::new(
            signature.fn_token.span(),
            "a #[scenario] test must be an `async fn`",
        ));
    }
    if !signature.generics.params.is_empty() {
        return Err(Error::new(
            signature.generics.span(),
            "a #[scenario] test cannot be generic",
        ));
    }
    let argument = match signature.inputs.iter().collect::<Vec<_>>().as_slice() {
        [FnArg::Typed(argument)] => (*argument).clone(),
        _ => {
            return Err(Error::new(
                signature.inputs.span(),
                "a #[scenario] test takes exactly one argument: `ctx: ScenarioContext`",
            ));
        }
    };

    let attributes = &function.attrs;
    let visibility = &function.vis;
    let name = &signature.ident;
    let output = &signature.output;
    let body = &function.block;
    let pattern = &argument.pat;
    let ty = &argument.ty;
    let scenario = &args.scenario;
    let today = match &args.today {
        Some(value) => quote!(::core::option::Option::Some(#value)),
        None => quote!(::core::option::Option::None),
    };
    let access = if args.mutable {
        quote!(::sptesting::Access::Mutable)
    } else {
        quote!(::sptesting::Access::ReadOnly)
    };
    let inner = Ident::new("__scenario_body", Span::call_site());
    let runtime = match (args.flavor, &args.worker_threads) {
        (Flavor::CurrentThread, _) => quote!(),
        (Flavor::MultiThread, None) => quote!(flavor = "multi_thread",),
        (Flavor::MultiThread, Some(count)) => {
            quote!(flavor = "multi_thread", worker_threads = #count,)
        }
    };

    Ok(quote! {
        #(#attributes)*
        #[::sptesting::__private::tokio::test(#runtime crate = "::sptesting::__private::tokio")]
        #visibility async fn #name() {
            async fn #inner(#pattern: #ty) #output #body
            ::sptesting::__private::run_test(
                ::sptesting::__private::TestSpec {
                    manifest_dir: ::core::env!("CARGO_MANIFEST_DIR"),
                    scenario: #scenario,
                    today: #today,
                    access: #access,
                },
                #inner,
            )
            .await
        }
    })
}
