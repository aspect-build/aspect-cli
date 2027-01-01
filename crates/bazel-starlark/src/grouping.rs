//! The statement groupings a profile can keep together (see
//! [`crate::profile::Grouping`]), as buildtools' printer decides them for
//! MODULE.bazel files.

use starlark_cst::{CallExpr, Expr};

use crate::profile::{Grouping, Tables};

fn is_call_to(x: &Expr, names: &[&str]) -> bool {
    matches!(x, Expr::Call(c) if c.x.as_ident().is_some_and(|n| names.contains(&n)))
}

fn keyword_arg<'a>(call: &'a CallExpr, name: &str) -> Option<&'a Expr> {
    call.list.iter().find_map(|a| match a {
        Expr::Assign(a) if a.lhs.as_ident() == Some(name) => Some(&a.rhs),
        _ => None,
    })
}

/// Whether a `bazel_dep` is a dev dependency: absent is false, `True` is true, any
/// other expression is assumed true.
fn is_dev_dependency(call: &CallExpr) -> bool {
    match keyword_arg(call, "dev_dependency") {
        None => false,
        Some(Expr::Ident(i)) => i.name == "True",
        Some(_) => true,
    }
}

/// The module extension proxy a statement uses, and whether the statement is a
/// `use_repo`: `use_repo(proxy, ...)`, `proxy.tag(...)` or
/// `proxy = use_extension(...)`, where the proxy may carry a type annotation.
fn used_extension_proxy(x: &Expr) -> (String, bool) {
    match x {
        Expr::Call(call) => {
            if call.x.as_ident() == Some("use_repo") {
                let proxy = call.list.first().and_then(|a| a.as_ident()).unwrap_or("");
                return (proxy.to_string(), true);
            }
            if let Expr::Dot(d) = &call.x {
                return (d.x.as_ident().unwrap_or("").to_string(), false);
            }
            (String::new(), false)
        }
        Expr::Assign(a) => {
            let name = match &a.lhs {
                Expr::Ident(i) => &i.name,
                Expr::TypedIdent(t) => &t.ident.name,
                _ => return (String::new(), false),
            };
            if is_call_to(&a.rhs, &["use_extension"]) {
                (name.to_string(), false)
            } else {
                (String::new(), false)
            }
        }
        _ => (String::new(), false),
    }
}

/// Whether grouping `g` keeps statement `s1` and the statement `s2` after it
/// together.
pub(crate) fn applies(g: Grouping, s1: &Expr, s2: &Expr, tables: &Tables) -> bool {
    match g {
        Grouping::BazelDepsOfSameType => match (s1, s2) {
            (Expr::Call(a), Expr::Call(b))
                if is_call_to(s1, &["bazel_dep"]) && is_call_to(s2, &["bazel_dep"]) =>
            {
                is_dev_dependency(a) == is_dev_dependency(b)
            }
            _ => false,
        },
        Grouping::BazelDepWithOverride => {
            if let (Expr::Call(dep), Expr::Call(ov)) = (s1, s2)
                && is_call_to(s1, &["bazel_dep"])
                && ov
                    .x
                    .as_ident()
                    .is_some_and(|n| tables.module_overrides.contains(n))
                && let (Some(Expr::String(name)), Some(Expr::String(module))) =
                    (keyword_arg(dep, "name"), keyword_arg(ov, "module_name"))
            {
                return name.value == module.value;
            }
            false
        }
        Grouping::SameExtensionProxy => {
            let (ext1, use_repo1) = used_extension_proxy(s1);
            if ext1.is_empty() {
                return false;
            }
            let (ext2, use_repo2) = used_extension_proxy(s2);
            ext1 == ext2 && (!use_repo1 || use_repo2)
        }
        Grouping::ConsecutiveIncludes => {
            is_call_to(s1, &["include"]) && is_call_to(s2, &["include"])
        }
    }
}
