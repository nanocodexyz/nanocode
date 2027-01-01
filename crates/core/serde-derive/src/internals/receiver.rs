use nanocode_macro_support as syntax;
use std::mem;
use syntax::{
    Data, DeriveInput, ExprPath, GenericArgument, GenericParam, Generics, Path, PathArguments,
    QSelf, ReturnType, Span, ToTokens, Type, TypeGroup, TypeImplTrait, TypeParamBound, TypeParen,
    TypePath, TypePtr, TypeReference, TypeSlice, TypeTraitObject, WherePredicate, parse_quote,
    respan,
};

pub fn replace_receiver(input: &mut DeriveInput) {
    let ident = &input.ident;
    let ty_generics = input.generics.split_for_impl().1;
    let self_ty = parse_quote!(#ident #ty_generics);
    let mut visitor = ReplaceReceiver(&self_ty);
    visitor.visit_generics_mut(&mut input.generics);
    visitor.visit_data_mut(&mut input.data);
}

struct ReplaceReceiver<'a>(&'a TypePath);

impl ReplaceReceiver<'_> {
    fn self_ty(&self, span: Span) -> TypePath {
        syntax::parse_tokens(respan(self.0.to_token_stream(), span)).unwrap()
    }

    fn self_to_qself(&self, qself: &mut Option<QSelf>, path: &mut Path) {
        if path.leading_colon.is_some() || path.segments[0].ident != "Self" {
            return;
        }
        let span = path.segments[0].ident.span();
        if path.segments.len() == 1 {
            let self_ty = self.self_ty(span);
            let variant = mem::replace(path, self_ty.path);
            for segment in &mut path.segments {
                if let PathArguments::AngleBracketed(bracketed) = &mut segment.arguments
                    && bracketed.colon2_token.is_none()
                    && !bracketed.args.is_empty()
                {
                    bracketed.colon2_token = Some(<syntax::token::PathSep>::default());
                }
            }
            if variant.segments.len() > 1 {
                path.segments
                    .push_punct(<syntax::token::PathSep>::default());
                path.segments.extend(variant.segments.into_pairs().skip(1));
            }
            return;
        }
        *qself = Some(QSelf {
            lt_token: syntax::token::Lt { span },
            ty: Box::new(Type::Path(self.self_ty(span))),
            position: 0,
            as_token: None,
            gt_token: syntax::token::Gt { span },
        });
        path.leading_colon = Some(**path.segments.pairs().next().unwrap().punct().unwrap());
        let segments = mem::take(&mut path.segments);
        path.segments = segments.into_pairs().skip(1).collect();
    }

    fn visit_qself_and_path(&mut self, qself: &mut Option<QSelf>, path: &mut Path) {
        if qself.is_none() {
            self.self_to_qself(qself, path);
        }
        if let Some(qself) = qself {
            self.visit_type_mut(&mut qself.ty);
        }
        self.visit_path_mut(path);
    }

    fn visit_type_mut(&mut self, ty: &mut Type) {
        match ty {
            Type::Path(node) => {
                if node.qself.is_none() && node.path.is_ident("Self") {
                    let span = node.path.segments[0].ident.span();
                    *ty = Type::Path(self.self_ty(span));
                } else {
                    self.visit_qself_and_path(&mut node.qself, &mut node.path);
                }
            }
            Type::Array(ty) => {
                self.visit_type_mut(&mut ty.elem);
                if let Ok(mut path) = syntax::parse_tokens::<ExprPath>(ty.len.clone()) {
                    self.visit_qself_and_path(&mut path.qself, &mut path.path);
                    ty.len = path.to_token_stream();
                }
            }
            Type::Group(TypeGroup { elem, .. })
            | Type::Paren(TypeParen { elem, .. })
            | Type::Ptr(TypePtr { elem, .. })
            | Type::Reference(TypeReference { elem, .. })
            | Type::Slice(TypeSlice { elem, .. }) => self.visit_type_mut(elem),
            Type::BareFn(ty) => {
                for arg in &mut ty.inputs {
                    self.visit_type_mut(&mut arg.ty);
                }
                if let ReturnType::Type(_, output) = &mut ty.output {
                    self.visit_type_mut(output);
                }
            }
            Type::ImplTrait(TypeImplTrait { bounds, .. })
            | Type::TraitObject(TypeTraitObject { bounds, .. }) => {
                for bound in bounds {
                    self.visit_bound_mut(bound);
                }
            }
            Type::Tuple(ty) => {
                for elem in &mut ty.elems {
                    self.visit_type_mut(elem);
                }
            }
            Type::Macro(_) | Type::Infer(_) | Type::Never(_) | Type::Verbatim(_) => {}
        }
    }

    fn visit_path_mut(&mut self, path: &mut Path) {
        for segment in &mut path.segments {
            match &mut segment.arguments {
                PathArguments::None => {}
                PathArguments::AngleBracketed(arguments) => {
                    for arg in &mut arguments.args {
                        match arg {
                            GenericArgument::Type(arg) => self.visit_type_mut(arg),
                            GenericArgument::AssocType(arg) => self.visit_type_mut(&mut arg.ty),
                            _ => {}
                        }
                    }
                }
                PathArguments::Parenthesized(arguments) => {
                    for arg in &mut arguments.inputs {
                        self.visit_type_mut(arg);
                    }
                    if let ReturnType::Type(_, output) = &mut arguments.output {
                        self.visit_type_mut(output);
                    }
                }
            }
        }
    }

    fn visit_bound_mut(&mut self, bound: &mut TypeParamBound) {
        if let TypeParamBound::Trait(bound) = bound {
            self.visit_path_mut(&mut bound.path);
        }
    }

    fn visit_generics_mut(&mut self, generics: &mut Generics) {
        for param in &mut generics.params {
            if let GenericParam::Type(param) = param {
                for bound in &mut param.bounds {
                    self.visit_bound_mut(bound);
                }
            }
        }
        if let Some(where_clause) = &mut generics.where_clause {
            for predicate in &mut where_clause.predicates {
                if let WherePredicate::Type(predicate) = predicate {
                    self.visit_type_mut(&mut predicate.bounded_ty);
                    for bound in &mut predicate.bounds {
                        self.visit_bound_mut(bound);
                    }
                }
            }
        }
    }

    fn visit_data_mut(&mut self, data: &mut Data) {
        match data {
            Data::Struct(data) => {
                for field in &mut data.fields {
                    self.visit_type_mut(&mut field.ty);
                }
            }
            Data::Enum(data) => {
                for variant in &mut data.variants {
                    for field in &mut variant.fields {
                        self.visit_type_mut(&mut field.ty);
                    }
                }
            }
            Data::Union(_) => {}
        }
    }
}
