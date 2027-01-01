use crate::internals::ast::{Container, Data};
use crate::internals::{attr, ungroup};
use nanocode_macro_support as syntax;
use std::collections::HashSet;
use syntax::{
    GenericArgument, GenericParam, Generics, Ident, Lifetime, LifetimeParam, Pair, Path,
    PathArguments, PredicateType, Punctuated, ReturnType, Span, TraitBound, TraitBoundModifier,
    Type, TypeArray, TypeGroup, TypeImplTrait, TypeParam, TypeParamBound, TypeParen, TypePath,
    TypePtr, TypeReference, TypeSlice, TypeTraitObject, WherePredicate, parse_quote,
};

fn extend_where(
    generics: &Generics,
    predicates: impl IntoIterator<Item = WherePredicate>,
) -> Generics {
    let mut generics = generics.clone();
    generics.make_where_clause().predicates.extend(predicates);
    generics
}

fn trait_predicate(bounded_ty: Type, bound: &Path) -> WherePredicate {
    WherePredicate::Type(PredicateType {
        lifetimes: None,
        bounded_ty,
        colon_token: <syntax::token::Colon>::default(),
        bounds: std::iter::once(TypeParamBound::Trait(TraitBound {
            paren_span: None,
            modifier: TraitBoundModifier::None,
            lifetimes: None,
            path: bound.clone(),
        }))
        .collect(),
    })
}

pub fn base_generics(
    cont: &Container,
    from_field: fn(&attr::Field) -> Option<&[WherePredicate]>,
    from_variant: fn(&attr::Variant) -> Option<&[WherePredicate]>,
) -> Generics {
    let params = cont
        .generics
        .params
        .iter()
        .map(|param| match param {
            GenericParam::Type(param) => GenericParam::Type(TypeParam {
                eq_token: None,
                default: None,
                ..param.clone()
            }),
            _ => param.clone(),
        })
        .collect();
    let generics = Generics {
        params,
        ..cont.generics.clone()
    };
    let field_preds = cont
        .data
        .all_fields()
        .filter_map(|f| from_field(&f.attrs))
        .flat_map(<[WherePredicate]>::to_vec);
    let variant_preds = match &cont.data {
        Data::Enum(variants) => variants
            .iter()
            .filter_map(|v| from_variant(&v.attrs))
            .flat_map(<[WherePredicate]>::to_vec)
            .collect(),
        Data::Struct(_, _) => Vec::new(),
    };
    extend_where(&generics, field_preds.chain(variant_preds))
}

pub fn with_where_predicates(generics: &Generics, predicates: &[WherePredicate]) -> Generics {
    extend_where(generics, predicates.iter().cloned())
}

pub fn with_bound(
    cont: &Container,
    generics: &Generics,
    filter: fn(&attr::Field, Option<&attr::Variant>) -> bool,
    bound: &Path,
) -> Generics {
    struct FindTyParams<'ast> {
        all: HashSet<Ident>,
        relevant: HashSet<Ident>,
        assoc: Vec<&'ast TypePath>,
    }

    impl<'ast> FindTyParams<'ast> {
        fn visit_field(&mut self, field: &'ast syntax::Field) {
            if let Type::Path(ty) = ungroup(&field.ty)
                && let Some(Pair::Punctuated(t, _)) = ty.path.segments.pairs().next()
                && self.all.contains(&t.ident)
            {
                self.assoc.push(ty);
            }
            self.visit_type(&field.ty);
        }

        fn visit_path(&mut self, path: &'ast Path) {
            if path
                .segments
                .last()
                .is_some_and(|s| s.ident == "PhantomData")
            {
                return;
            }
            if path.leading_colon.is_none() && path.segments.len() == 1 {
                let id = &path.segments[0].ident;
                if self.all.contains(id) {
                    self.relevant.insert(id.clone());
                }
            }
            for seg in &path.segments {
                match &seg.arguments {
                    PathArguments::None => {}
                    PathArguments::AngleBracketed(args) => {
                        for arg in &args.args {
                            match arg {
                                GenericArgument::Type(t) => self.visit_type(t),
                                GenericArgument::AssocType(t) => self.visit_type(&t.ty),
                                _ => {}
                            }
                        }
                    }
                    PathArguments::Parenthesized(args) => {
                        for arg in &args.inputs {
                            self.visit_type(arg);
                        }
                        if let ReturnType::Type(_, out) = &args.output {
                            self.visit_type(out);
                        }
                    }
                }
            }
        }

        fn visit_type(&mut self, ty: &'ast Type) {
            match ty {
                Type::Array(TypeArray { elem, .. })
                | Type::Group(TypeGroup { elem, .. })
                | Type::Paren(TypeParen { elem, .. })
                | Type::Ptr(TypePtr { elem, .. })
                | Type::Reference(TypeReference { elem, .. })
                | Type::Slice(TypeSlice { elem, .. }) => self.visit_type(elem),
                Type::BareFn(ty) => {
                    for arg in &ty.inputs {
                        self.visit_type(&arg.ty);
                    }
                    if let ReturnType::Type(_, out) = &ty.output {
                        self.visit_type(out);
                    }
                }
                Type::ImplTrait(TypeImplTrait { bounds, .. })
                | Type::TraitObject(TypeTraitObject { bounds, .. }) => {
                    for b in bounds {
                        if let TypeParamBound::Trait(b) = b {
                            self.visit_path(&b.path);
                        }
                    }
                }
                Type::Path(ty) => {
                    if let Some(qself) = &ty.qself {
                        self.visit_type(&qself.ty);
                    }
                    self.visit_path(&ty.path);
                }
                Type::Tuple(ty) => {
                    for elem in &ty.elems {
                        self.visit_type(elem);
                    }
                }
                Type::Macro(_) | Type::Infer(_) | Type::Never(_) | Type::Verbatim(_) => {}
            }
        }
    }

    let mut visitor = FindTyParams {
        all: generics.type_params().map(|p| p.ident.clone()).collect(),
        relevant: HashSet::new(),
        assoc: Vec::new(),
    };
    match &cont.data {
        Data::Enum(variants) => {
            for v in variants {
                for f in v.fields.iter().filter(|f| filter(&f.attrs, Some(&v.attrs))) {
                    visitor.visit_field(f.original);
                }
            }
        }
        Data::Struct(_, fields) => {
            for f in fields.iter().filter(|f| filter(&f.attrs, None)) {
                visitor.visit_field(f.original);
            }
        }
    }

    let new_preds = generics
        .type_params()
        .map(|p| p.ident.clone())
        .filter(|id| visitor.relevant.contains(id))
        .map(|id| TypePath {
            qself: None,
            path: id.into(),
        })
        .chain(visitor.assoc.into_iter().cloned())
        .map(|ty| trait_predicate(Type::Path(ty), bound));

    extend_where(generics, new_preds)
}

pub fn with_self_bound(cont: &Container, generics: &Generics, bound: &Path) -> Generics {
    assert!(
        cont.generics.const_params().next().is_none(),
        "Serde does not support const generics yet"
    );
    let ident = &cont.ident;
    let (_, ty_generics, _) = cont.generics.split_for_impl();
    let self_ty: Type = parse_quote!(#ident #ty_generics);
    extend_where(generics, std::iter::once(trait_predicate(self_ty, bound)))
}

pub fn with_lifetime_bound(generics: &Generics, lifetime: &str) -> Generics {
    let bound = Lifetime::new(lifetime, Span::call_site());
    let def = LifetimeParam {
        attrs: Vec::new(),
        lifetime: bound.clone(),
        colon_token: None,
        bounds: Punctuated::new(),
    };
    let params = std::iter::once(GenericParam::Lifetime(def))
        .chain(generics.params.iter().cloned().map(|mut param| {
            match &mut param {
                GenericParam::Lifetime(p) => p.bounds.push(bound.clone()),
                GenericParam::Type(p) => p.bounds.push(TypeParamBound::Lifetime(bound.clone())),
                GenericParam::Const(_) => {}
            }
            param
        }))
        .collect();
    Generics {
        params,
        ..generics.clone()
    }
}
