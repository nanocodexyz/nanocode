use crate::internals::ast::{Container, Data, Field, Style};
use crate::internals::attr::{Default, Identifier, TagType};
use crate::internals::{Ctxt, Derive, ungroup};
use nanocode_macro_support as syntax;
use syntax::{Member, Type};

pub fn check(cx: &Ctxt, cont: &mut Container, derive: Derive) {
    if let (Default::None, Data::Struct(Style::Tuple, fields)) = (&cont.attrs.default, &cont.data) {
        let mut first_default = None;
        for (i, field) in fields.iter().enumerate() {
            if field.attrs.skip_deserializing {
                continue;
            }
            if field.attrs.default.is_none() {
                if let Some(first) = first_default {
                    cx.error_spanned_by(
                        field.ty,
                        format!(
                            "field must have #[serde(default)] because previous field {} has #[serde(default)]",
                            first
                        ),
                    );
                }
            } else if first_default.is_none() {
                first_default = Some(i);
            }
        }
    }
    if let Some(remote) = &cont.attrs.remote
        && !cont.generics.params.is_empty()
        && !remote.segments.last().unwrap().arguments.is_none()
    {
        cx.error_spanned_by(remote, "remove generic parameters from this path");
    }
    if cont.data.has_getter() {
        match cont.data {
            Data::Enum(_) => cx.error_spanned_by(
                cont.original,
                "#[serde(getter = \"...\")] is not allowed in an enum",
            ),
            Data::Struct(_, _) if cont.attrs.remote.is_none() => cx.error_spanned_by(
                cont.original,
                "#[serde(getter = \"...\")] can only be used in structs that have #[serde(remote = \"...\")]",
            ),
            Data::Struct(_, _) => {}
        }
    }
    if let TagType::Adjacent { tag, content } = &cont.attrs.tag
        && tag == content
    {
        cx.error_spanned_by(
            cont.original,
            format!(
                "enum tags `{}` for type and content conflict with each other",
                tag
            ),
        );
    }
    if cont.attrs.type_from.is_some() && cont.attrs.type_try_from.is_some() {
        cx.error_spanned_by(
            cont.original,
            "#[serde(from = \"...\")] and #[serde(try_from = \"...\")] conflict with each other",
        );
    }
    check_flatten(cx, cont);
    check_enum_invariants(cx, cont);
    check_transparent(cx, cont, derive);
}

fn check_flatten(cx: &Ctxt, cont: &Container) {
    let check_fields = |style: Style, fields: &[Field]| {
        let kind = match style {
            Style::Tuple => "tuple",
            Style::Newtype => "newtype",
            _ => return,
        };
        for f in fields.iter().filter(|f| f.attrs.flatten) {
            cx.error_spanned_by(
                f.original,
                format!("#[serde(flatten)] cannot be used on {} structs", kind),
            );
        }
    };
    match &cont.data {
        Data::Enum(variants) => variants
            .iter()
            .for_each(|v| check_fields(v.style, &v.fields)),
        Data::Struct(style, fields) => check_fields(*style, fields),
    }
}

fn check_enum_invariants(cx: &Ctxt, cont: &Container) {
    let Data::Enum(variants) = &cont.data else {
        return;
    };
    let mut tag_conflict_reported = false;
    for (i, variant) in variants.iter().enumerate() {
        let id_msg = match (
            variant.style,
            cont.attrs.identifier,
            variant.attrs.other,
            &cont.attrs.tag,
        ) {
            (_, Identifier::Variant, true, _) => {
                Some("#[serde(other)] may not be used on a variant identifier")
            }
            (_, Identifier::No, true, TagType::None) => {
                Some("#[serde(other)] cannot appear on untagged enum")
            }
            (Style::Unit, Identifier::Field | Identifier::No, true, _)
                if i < variants.len() - 1 =>
            {
                Some("#[serde(other)] must be on the last variant")
            }
            (Style::Unit, Identifier::Field | Identifier::No, true, _) => None,
            (_, Identifier::Field | Identifier::No, true, _) => {
                Some("#[serde(other)] must be on a unit variant")
            }
            (_, Identifier::No, false, _) | (Style::Unit, _, false, _) => None,
            (Style::Newtype, Identifier::Field, false, _) => {
                if i < variants.len() - 1 {
                    cx.error_spanned_by(
                        variant.original,
                        format!("`{}` must be the last variant", variant.ident),
                    );
                }
                None
            }
            (_, Identifier::Field, false, _) => {
                Some("#[serde(field_identifier)] may only contain unit variants")
            }
            (_, Identifier::Variant, false, _) => {
                Some("#[serde(variant_identifier)] may only contain unit variants")
            }
        };
        if let Some(msg) = id_msg {
            cx.error_spanned_by(variant.original, msg);
        }

        for (with_present, with_name, skip_var, skip_name) in [
            (
                variant.attrs.serialize_with.is_some(),
                "serialize_with",
                variant.attrs.skip_serializing,
                "skip_serializing",
            ),
            (
                variant.attrs.deserialize_with.is_some(),
                "deserialize_with",
                variant.attrs.skip_deserializing,
                "skip_deserializing",
            ),
        ] {
            if !with_present {
                continue;
            }
            if skip_var {
                cx.error_spanned_by(
                    variant.original,
                    format!(
                        "variant `{}` cannot have both #[serde({})] and #[serde({})]",
                        variant.ident, with_name, skip_name
                    ),
                );
            }
            for field in &variant.fields {
                let member = match &field.member {
                    Member::Named(id) => format!("`{}`", id),
                    Member::Unnamed(idx) => format!("#{}", idx.index),
                };
                let check_field = |bad: bool, attr: &str| {
                    if bad {
                        cx.error_spanned_by(
                            variant.original,
                            format!(
                                "variant `{}` cannot have both #[serde({})] and a field {} marked with #[serde({})]",
                                variant.ident, with_name, member, attr
                            ),
                        );
                    }
                };
                if with_name == "serialize_with" {
                    check_field(field.attrs.skip_serializing, "skip_serializing");
                    check_field(
                        field.attrs.skip_serializing_if.is_some(),
                        "skip_serializing_if",
                    );
                } else {
                    check_field(field.attrs.skip_deserializing, "skip_deserializing");
                }
            }
        }

        if !tag_conflict_reported
            && matches!(variant.style, Style::Struct)
            && !variant.attrs.untagged
            && let TagType::Internal { tag } = &cont.attrs.tag
        {
            let conflict = variant.fields.iter().any(|f| {
                (!(f.attrs.skip_serializing || variant.attrs.skip_serializing)
                    && f.attrs.name.serialize.value == *tag)
                    || (!(f.attrs.skip_deserializing || variant.attrs.skip_deserializing)
                        && f.attrs
                            .name
                            .deserialize_aliases
                            .iter()
                            .any(|n| n.value == *tag))
            });
            if conflict {
                cx.error_spanned_by(
                    cont.original,
                    format!("variant field name `{}` conflicts with internal tag", tag),
                );
                tag_conflict_reported = true;
            }
        }
    }
}

fn check_transparent(cx: &Ctxt, cont: &mut Container, derive: Derive) {
    if !cont.attrs.transparent {
        return;
    }
    for (present, name) in [
        (cont.attrs.type_from.is_some(), "from"),
        (cont.attrs.type_try_from.is_some(), "try_from"),
        (cont.attrs.type_into.is_some(), "into"),
    ] {
        if present {
            cx.error_spanned_by(
                cont.original,
                format!(
                    "#[serde(transparent)] is not allowed with #[serde({} = \"...\")]",
                    name
                ),
            );
        }
    }
    let fields = match &mut cont.data {
        Data::Enum(_) => {
            cx.error_spanned_by(
                cont.original,
                "#[serde(transparent)] is not allowed on an enum",
            );
            return;
        }
        Data::Struct(Style::Unit, _) => {
            cx.error_spanned_by(
                cont.original,
                "#[serde(transparent)] is not allowed on a unit struct",
            );
            return;
        }
        Data::Struct(_, fields) => fields,
    };

    let mut transparent_field = None;
    for field in fields {
        let is_phantom = matches!(
            ungroup(field.ty),
            Type::Path(ty) if ty.path.segments.last().is_some_and(|s| s.ident == "PhantomData")
        );
        let allowed = !is_phantom
            && match derive {
                Derive::Serialize => !field.attrs.skip_serializing,
                Derive::Deserialize => {
                    !field.attrs.skip_deserializing && field.attrs.default.is_none()
                }
            };
        if allowed {
            if transparent_field.is_some() {
                cx.error_spanned_by(
                    cont.original,
                    "#[serde(transparent)] requires struct to have at most one transparent field",
                );
                return;
            }
            transparent_field = Some(field);
        }
    }
    match transparent_field {
        Some(field) => field.attrs.transparent = true,
        None => cx.error_spanned_by(
            cont.original,
            match derive {
                Derive::Serialize => "#[serde(transparent)] requires at least one field that is not skipped",
                Derive::Deserialize => "#[serde(transparent)] requires at least one field that is neither skipped nor has a default",
            },
        ),
    }
}
