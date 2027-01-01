use std::{borrow::Cow, cmp::min, collections::HashSet, fmt::Write};

use serde_json::{Map, Value};

use crate::{util::*, *};

pub(crate) fn validate<'s, 'v>(
    v: &'v Value,
    schema: &'s Schema,
    schemas: &'s Schemas,
    bool_result: bool,
) -> Result<(), ValidationError<'s, 'v>> {
    let scope = Scope {
        sch: schema.idx,
        ref_kw: None,
        vid: 0,
        parent: None,
    };
    let mut vloc = Vec::with_capacity(8);
    let result = Validator {
        v,
        vloc: &mut vloc,
        schema,
        schemas,
        scope,
        uneval: Uneval::from(v, schema, false),
        errors: Vec::new(),
        bool_result,
    }
    .validate();
    match result {
        Err(err) => {
            let causes = if matches!(err.kind, ErrorKind::Group) {
                err.causes
            } else {
                vec![err]
            };
            Err(ValidationError {
                schema_url: &schema.loc,
                instance_location: InstanceLocation::default(),
                kind: ErrorKind::Schema { url: &schema.loc },
                causes,
            })
        }
        Ok(_) => Ok(()),
    }
}

struct Validator<'v, 's, 'd, 'e> {
    v: &'v Value,
    vloc: &'e mut Vec<InstanceToken<'v>>,
    schema: &'s Schema,
    schemas: &'s Schemas,
    scope: Scope<'d>,
    uneval: Uneval<'v>,
    errors: Vec<ValidationError<'s, 'v>>,
    bool_result: bool,
}

impl<'v, 's> Validator<'v, 's, '_, '_> {
    fn validate(mut self) -> Result<Uneval<'v>, ValidationError<'s, 'v>> {
        let (s, v) = (self.schema, self.v);
        if let Some(b) = s.boolean {
            return if b {
                Ok(self.uneval)
            } else {
                Err(self.error(ErrorKind::FalseSchema))
            };
        }
        if let Some(scp) = self.scope.check_cycle() {
            return Err(self.error(ErrorKind::RefCycle {
                url: &s.loc,
                kw_loc1: self.kw_loc(&self.scope),
                kw_loc2: self.kw_loc(scp),
            }));
        }
        if !s.types.is_empty() {
            let got = Type::of(v);
            let matched = s.types.contains(got)
                || (s.types.contains(Type::Integer)
                    && (s.draft_version != 4
                        || v.as_number().is_some_and(|n| n.is_i64() || n.is_u64()))
                    && is_integer(v));
            if !matched {
                return Err(self.error(ErrorKind::Type { got, want: s.types }));
            }
        }
        if let Some(c) = &s.constant
            && !equals(v, c)
        {
            return Err(self.error(ErrorKind::Const { want: c }));
        }
        if let Some(Enum { types, values }) = &s.enum_
            && (!types.contains(Type::of(v)) || !values.iter().any(|e| equals(e, v)))
        {
            return Err(self.error(ErrorKind::Enum { want: values }));
        }
        if let Some(format) = &s.format
            && let Err(err) = (format.func)(v)
        {
            self.add_error(ErrorKind::Format {
                got: Cow::Borrowed(v),
                want: format.name,
                err,
            });
        }
        if let Some(ref_) = s.ref_ {
            let result = self.validate_ref(ref_, "$ref");
            if s.draft_version < 2019 {
                return result.map(|_| self.uneval);
            }
            self.push_err(result);
        }
        match v {
            Value::Object(obj) => self.obj_validate(obj),
            Value::Array(arr) => self.arr_validate(arr),
            Value::String(str) => self.str_validate(str),
            Value::Number(num) => self.num_validate(num),
            _ => {}
        }
        if self.errors.is_empty() || !self.bool_result {
            if s.draft_version >= 2019 {
                self.refs_validate();
            }
            self.cond_validate();
            if s.draft_version >= 2019 {
                self.uneval_validate();
            }
        }
        match self.errors.len() {
            0 => Ok(self.uneval),
            1 => Err(self.errors.remove(0)),
            _ => {
                let mut e = self.error(ErrorKind::Group);
                e.causes = self.errors;
                Err(e)
            }
        }
    }

    fn push_err(&mut self, res: Result<(), ValidationError<'s, 'v>>) {
        if let Err(e) = res {
            self.errors.push(e);
        }
    }

    fn obj_validate(&mut self, obj: &'v Map<String, Value>) {
        let s = self.schema;
        if let Some(min) = &s.min_properties
            && compare_count(obj.len(), min).is_lt()
        {
            self.add_error(ErrorKind::MinProperties {
                got: obj.len(),
                want: min,
            });
        }
        if let Some(max) = &s.max_properties
            && compare_count(obj.len(), max).is_gt()
        {
            self.add_error(ErrorKind::MaxProperties {
                got: obj.len(),
                want: max,
            });
        }
        if !s.required.is_empty()
            && let Some(want) = self.find_missing(obj, &s.required)
        {
            self.add_error(ErrorKind::Required { want });
        }
        if self.bool_result && !self.errors.is_empty() {
            return;
        }
        for (prop, dep) in &s.dependencies {
            if obj.contains_key(prop) {
                match dep {
                    Dependency::Props(req) => {
                        if let Some(missing) = self.find_missing(obj, req) {
                            self.add_error(ErrorKind::Dependency { prop, missing });
                        }
                    }
                    Dependency::SchemaRef(sch) => {
                        let r = self.validate_self(*sch);
                        self.push_err(r);
                    }
                }
            }
        }
        let mut additional_props = Vec::new();
        for (pname, pvalue) in obj {
            if self.bool_result && !self.errors.is_empty() {
                return;
            }
            let mut evaluated = false;
            if let Some(&sch) = s.properties.get(pname) {
                evaluated = true;
                let r = self.validate_val(sch, pvalue, InstanceToken::from(pname.as_str()));
                self.push_err(r);
            }
            for (regex, sch) in &s.pattern_properties {
                if regex.is_match(pname) {
                    evaluated = true;
                    let r = self.validate_val(*sch, pvalue, InstanceToken::from(pname.as_str()));
                    self.push_err(r);
                }
            }
            if !evaluated && let Some(additional) = &s.additional_properties {
                evaluated = true;
                match additional {
                    Additional::Bool(false) => additional_props.push(pname.into()),
                    Additional::Bool(true) => {}
                    Additional::SchemaRef(sch) => {
                        let r =
                            self.validate_val(*sch, pvalue, InstanceToken::from(pname.as_str()));
                        self.push_err(r);
                    }
                }
            }
            if evaluated {
                self.uneval.props.remove(pname);
            }
        }
        if !additional_props.is_empty() {
            self.add_error(ErrorKind::AdditionalProperties {
                got: additional_props,
            });
        }
        if s.draft_version == 4 {
            return;
        }
        if let Some(sch) = s.property_names {
            for pname in obj.keys() {
                let v = Value::String(pname.to_owned());
                if let Err(mut e) = self.schemas.validate(&v, sch) {
                    e.schema_url = &s.loc;
                    e.kind = ErrorKind::PropertyName {
                        prop: pname.to_owned(),
                    };
                    self.errors.push(e.clone_static());
                }
            }
        }
        if s.draft_version == 6 {
            return;
        }
        for (pname, sch) in &s.dependent_schemas {
            if obj.contains_key(pname) {
                let r = self.validate_self(*sch);
                self.push_err(r);
            }
        }
        for (prop, req) in &s.dependent_required {
            if obj.contains_key(prop)
                && let Some(missing) = self.find_missing(obj, req)
            {
                self.add_error(ErrorKind::DependentRequired { prop, missing });
            }
        }
    }

    fn arr_validate(&mut self, arr: &'v [Value]) {
        let (s, len) = (self.schema, arr.len());
        if let Some(min) = &s.min_items
            && compare_count(len, min).is_lt()
        {
            self.add_error(ErrorKind::MinItems {
                got: len,
                want: min,
            });
        }
        if let Some(max) = &s.max_items
            && compare_count(len, max).is_gt()
        {
            self.add_error(ErrorKind::MaxItems {
                got: len,
                want: max,
            });
        }
        if len > 1
            && s.unique_items
            && let Some((i, j)) = duplicates(arr)
        {
            self.add_error(ErrorKind::UniqueItems { got: [i, j] });
        }
        if s.draft_version < 2020 {
            let mut evaluated = 0;
            match &s.items {
                Some(Items::SchemaRef(sch)) => {
                    for (i, item) in arr.iter().enumerate() {
                        let r = self.validate_val(*sch, item, InstanceToken::Item(i));
                        self.push_err(r);
                    }
                    evaluated = len;
                }
                Some(Items::SchemaRefs(list)) => {
                    for (i, (item, sch)) in arr.iter().zip(list).enumerate() {
                        let r = self.validate_val(*sch, item, InstanceToken::Item(i));
                        self.push_err(r);
                    }
                    evaluated = min(list.len(), len);
                }
                None => {}
            }
            match &s.additional_items {
                Some(Additional::Bool(false)) if evaluated != len => {
                    self.add_error(ErrorKind::AdditionalItems {
                        got: len - evaluated,
                    });
                }
                Some(Additional::SchemaRef(sch)) => {
                    for (i, item) in arr[evaluated..].iter().enumerate() {
                        let r = self.validate_val(*sch, item, InstanceToken::Item(i));
                        self.push_err(r);
                    }
                }
                _ => {}
            }
        } else {
            for (i, (sch, item)) in s.prefix_items.iter().zip(arr).enumerate() {
                let r = self.validate_val(*sch, item, InstanceToken::Item(i));
                self.push_err(r);
            }
            if let Some(sch) = s.items2020 {
                let evaluated = min(s.prefix_items.len(), len);
                for (i, item) in arr[evaluated..].iter().enumerate() {
                    let r = self.validate_val(sch, item, InstanceToken::Item(i));
                    self.push_err(r);
                }
            }
        }
        if let Some(sch) = s.contains {
            let (mut matched, mut errors) = (Vec::new(), Vec::new());
            for (i, item) in arr.iter().enumerate() {
                match self.validate_val(sch, item, InstanceToken::Item(i)) {
                    Err(e) => errors.push(e),
                    Ok(()) => {
                        matched.push(i);
                        if s.draft_version >= 2020 {
                            self.uneval.items.remove(&i);
                        }
                    }
                }
            }
            if let Some(min) = &s.min_contains {
                if compare_count(matched.len(), min).is_lt() {
                    let mut e = self.error(ErrorKind::MinContains {
                        got: matched.clone(),
                        want: min,
                    });
                    e.causes = errors;
                    self.errors.push(e);
                }
            } else if matched.is_empty() {
                let mut e = self.error(ErrorKind::Contains);
                e.causes = errors;
                self.errors.push(e);
            }
            if let Some(max) = &s.max_contains
                && compare_count(matched.len(), max).is_gt()
            {
                self.add_error(ErrorKind::MaxContains {
                    got: matched,
                    want: max,
                });
            }
        }
    }

    fn str_validate(&mut self, str: &'v str) {
        let s = self.schema;
        let mut len = None;
        if let Some(min) = &s.min_length {
            let n = *len.get_or_insert_with(|| str.chars().count());
            if compare_count(n, min).is_lt() {
                self.add_error(ErrorKind::MinLength { got: n, want: min });
            }
        }
        if let Some(max) = &s.max_length {
            let n = *len.get_or_insert_with(|| str.chars().count());
            if compare_count(n, max).is_gt() {
                self.add_error(ErrorKind::MaxLength { got: n, want: max });
            }
        }
        if let Some(regex) = &s.pattern
            && !regex.is_match(str)
        {
            self.add_error(ErrorKind::Pattern {
                got: str.into(),
                want: regex.as_str(),
            });
        }
        if s.draft_version == 6 {
            return;
        }
        let mut decoded = Some(Cow::from(str.as_bytes()));
        if let Some(decoder) = &s.content_encoding {
            match (decoder.func)(str) {
                Ok(bytes) => decoded = Some(Cow::from(bytes)),
                Err(err) => {
                    decoded = None;
                    self.add_error(ErrorKind::ContentEncoding {
                        want: decoder.name,
                        err,
                    });
                }
            }
        }
        let mut deserialized = None;
        if let (Some(mt), Some(decoded)) = (&s.content_media_type, decoded) {
            match (mt.func)(decoded.as_ref(), s.content_schema.is_some()) {
                Ok(des) => deserialized = des,
                Err(err) => self.add_error(ErrorKind::ContentMediaType {
                    got: decoded.into(),
                    want: mt.name,
                    err,
                }),
            }
        }
        if let (Some(sch), Some(v)) = (s.content_schema, deserialized)
            && let Err(mut e) = self.schemas.validate(&v, sch)
        {
            e.schema_url = &s.loc;
            e.kind = ErrorKind::ContentSchema;
            self.errors.push(e.clone_static());
        }
    }

    fn num_validate(&mut self, num: &'v Number) {
        let s = self.schema;
        if let Some(want) = &s.minimum
            && compare_num(num, want).is_lt()
        {
            self.add_error(ErrorKind::Minimum {
                got: Cow::Borrowed(num),
                want,
            });
        }
        if let Some(want) = &s.maximum
            && compare_num(num, want).is_gt()
        {
            self.add_error(ErrorKind::Maximum {
                got: Cow::Borrowed(num),
                want,
            });
        }
        if let Some(want) = &s.exclusive_minimum
            && !compare_num(num, want).is_gt()
        {
            self.add_error(ErrorKind::ExclusiveMinimum {
                got: Cow::Borrowed(num),
                want,
            });
        }
        if let Some(want) = &s.exclusive_maximum
            && !compare_num(num, want).is_lt()
        {
            self.add_error(ErrorKind::ExclusiveMaximum {
                got: Cow::Borrowed(num),
                want,
            });
        }
        if let Some(want) = &s.multiple_of
            && !multiple_of(num, want)
        {
            self.add_error(ErrorKind::MultipleOf {
                got: Cow::Borrowed(num),
                want,
            });
        }
    }

    fn refs_validate(&mut self) {
        let s = self.schema;
        if let Some(mut sch) = s.recursive_ref {
            if self.schemas.get(sch).recursive_anchor {
                sch = self.resolve_scope(sch, |sc, base| base.recursive_anchor.then_some(sc.sch));
            }
            let r = self.validate_ref(sch, "$recursiveRef");
            self.push_err(r);
        }
        if let Some(dref) = &s.dynamic_ref {
            let mut sch = dref.sch;
            if let Some(anchor) = &dref.anchor
                && self.schemas.get(sch).dynamic_anchor == dref.anchor
            {
                sch = self.resolve_scope(sch, |_, base| base.dynamic_anchors.get(anchor).copied());
            }
            let r = self.validate_ref(sch, "$dynamicRef");
            self.push_err(r);
        }
    }

    fn resolve_scope(
        &self,
        mut sch: SchemaIndex,
        f: impl Fn(&Scope, &Schema) -> Option<SchemaIndex>,
    ) -> SchemaIndex {
        let mut scope = &self.scope;
        loop {
            let base = self.schemas.get(self.schemas.get(scope.sch).resource);
            if let Some(found) = f(scope, base) {
                sch = found;
            }
            match scope.parent {
                Some(parent) => scope = parent,
                None => return sch,
            }
        }
    }

    fn validate_ref(
        &mut self,
        sch: SchemaIndex,
        kw: &'static str,
    ) -> Result<(), ValidationError<'s, 'v>> {
        if let Err(err) = self._validate_self(sch, Some(kw), false) {
            let url = &self.schemas.get(sch).loc;
            let mut ref_err = self.error(ErrorKind::Reference { kw, url });
            if matches!(err.kind, ErrorKind::Group) {
                ref_err.causes = err.causes;
            } else {
                ref_err.causes.push(err);
            }
            return Err(ref_err);
        }
        Ok(())
    }

    fn cond_validate(&mut self) {
        let s = self.schema;
        if let Some(not) = s.not
            && self._validate_self(not, None, true).is_ok()
        {
            self.add_error(ErrorKind::Not);
        }
        if !s.all_of.is_empty() {
            let mut errors = Vec::new();
            for &sch in &s.all_of {
                if let Err(e) = self.validate_self(sch) {
                    errors.push(e);
                    if self.bool_result {
                        break;
                    }
                }
            }
            if !errors.is_empty() {
                self.add_errors(errors, ErrorKind::AllOf);
            }
        }
        if !s.any_of.is_empty() {
            let (mut matched, mut errors) = (false, Vec::new());
            for &sch in &s.any_of {
                match self.validate_self(sch) {
                    Ok(()) => {
                        matched = true;
                        if self.uneval.is_empty() {
                            break;
                        }
                    }
                    Err(e) => errors.push(e),
                }
            }
            if !matched {
                self.add_errors(errors, ErrorKind::AnyOf);
            }
        }
        if !s.one_of.is_empty() {
            let (mut matched, mut errors) = (None, Vec::new());
            for (i, &sch) in s.one_of.iter().enumerate() {
                match self._validate_self(sch, None, matched.is_some()) {
                    Err(e) if matched.is_none() => errors.push(e),
                    Err(_) => {}
                    Ok(()) => match matched {
                        None => matched = Some(i),
                        Some(prev) => {
                            self.add_error(ErrorKind::OneOf(Some((prev, i))));
                            break;
                        }
                    },
                }
            }
            if matched.is_none() {
                self.add_errors(errors, ErrorKind::OneOf(None));
            }
        }
        if let Some(if_) = s.if_ {
            let branch = if self._validate_self(if_, None, true).is_ok() {
                s.then
            } else {
                s.else_
            };
            if let Some(sch) = branch {
                let r = self.validate_self(sch);
                self.push_err(r);
            }
        }
    }

    fn uneval_validate(&mut self) {
        if let (Some(sch), Value::Object(obj)) = (self.schema.unevaluated_properties, self.v) {
            let uneval = std::mem::take(&mut self.uneval);
            for pname in &uneval.props {
                if let Some(pvalue) = obj.get(*pname) {
                    let r = self.validate_val(sch, pvalue, InstanceToken::from(pname.as_str()));
                    self.push_err(r);
                }
            }
            self.uneval.props.clear();
        }
        if let (Some(sch), Value::Array(arr)) = (self.schema.unevaluated_items, self.v) {
            let uneval = std::mem::take(&mut self.uneval);
            for &i in &uneval.items {
                if let Some(pvalue) = arr.get(i) {
                    let r = self.validate_val(sch, pvalue, InstanceToken::Item(i));
                    self.push_err(r);
                }
            }
            self.uneval.items.clear();
        }
    }

    fn validate_val(
        &mut self,
        sch: SchemaIndex,
        v: &'v Value,
        token: InstanceToken<'v>,
    ) -> Result<(), ValidationError<'s, 'v>> {
        if self.vloc.len() == self.scope.vid {
            self.vloc.push(token);
        } else {
            self.vloc[self.scope.vid] = token;
        }
        let schema = self.schemas.get(sch);
        Validator {
            v,
            vloc: self.vloc,
            schema,
            schemas: self.schemas,
            scope: self.scope.child(sch, None, self.scope.vid + 1),
            uneval: Uneval::from(v, schema, false),
            errors: Vec::new(),
            bool_result: self.bool_result,
        }
        .validate()
        .map(|_| ())
    }

    fn _validate_self(
        &mut self,
        sch: SchemaIndex,
        ref_kw: Option<&'static str>,
        bool_result: bool,
    ) -> Result<(), ValidationError<'s, 'v>> {
        let schema = self.schemas.get(sch);
        let result = Validator {
            v: self.v,
            vloc: self.vloc,
            schema,
            schemas: self.schemas,
            scope: self.scope.child(sch, ref_kw, self.scope.vid),
            uneval: Uneval::from(self.v, schema, !self.uneval.is_empty()),
            errors: Vec::new(),
            bool_result: self.bool_result || bool_result,
        }
        .validate();
        if let Ok(reply) = &result {
            self.uneval.merge(reply);
        }
        result.map(|_| ())
    }

    fn validate_self(&mut self, sch: SchemaIndex) -> Result<(), ValidationError<'s, 'v>> {
        self._validate_self(sch, None, false)
    }

    fn error(&self, kind: ErrorKind<'s, 'v>) -> ValidationError<'s, 'v> {
        if self.bool_result {
            return ValidationError {
                schema_url: &self.schema.loc,
                instance_location: InstanceLocation::default(),
                kind: ErrorKind::Group,
                causes: Vec::new(),
            };
        }
        ValidationError {
            schema_url: &self.schema.loc,
            instance_location: InstanceLocation {
                tokens: self.vloc[..self.scope.vid].to_vec(),
            },
            kind,
            causes: Vec::new(),
        }
    }

    fn add_error(&mut self, kind: ErrorKind<'s, 'v>) {
        self.errors.push(self.error(kind));
    }

    fn add_errors(&mut self, errors: Vec<ValidationError<'s, 'v>>, kind: ErrorKind<'s, 'v>) {
        if errors.len() == 1 {
            self.errors.extend(errors);
        } else {
            let mut err = self.error(kind);
            err.causes = errors;
            self.errors.push(err);
        }
    }

    fn kw_loc(&self, mut scope: &Scope) -> String {
        let mut loc = String::new();
        while let Some(parent) = scope.parent {
            if let Some(kw) = scope.ref_kw {
                loc.insert_str(0, kw);
                loc.insert(0, '/');
            } else {
                let cur = &self.schemas.get(scope.sch).loc;
                let p = &self.schemas.get(parent.sch).loc;
                loc.insert_str(0, &cur[p.len()..]);
            }
            scope = parent;
        }
        loc
    }

    fn find_missing(
        &self,
        obj: &'v Map<String, Value>,
        required: &'s [String],
    ) -> Option<Vec<&'s str>> {
        let mut missing = required
            .iter()
            .map(String::as_str)
            .filter(|p| !obj.contains_key(*p));
        if self.bool_result {
            missing.next().map(|_| Vec::new())
        } else {
            let list: Vec<_> = missing.collect();
            (!list.is_empty()).then_some(list)
        }
    }
}

#[derive(Default)]
struct Uneval<'v> {
    props: HashSet<&'v String>,
    items: HashSet<usize>,
}

impl<'v> Uneval<'v> {
    fn is_empty(&self) -> bool {
        self.props.is_empty() && self.items.is_empty()
    }

    fn from(v: &'v Value, sch: &Schema, caller_needs: bool) -> Self {
        let mut uneval = Self::default();
        match v {
            Value::Object(obj)
                if !sch.all_props_evaluated
                    && (caller_needs || sch.unevaluated_properties.is_some()) =>
            {
                uneval.props = obj.keys().collect();
            }
            Value::Array(arr)
                if !sch.all_items_evaluated
                    && (caller_needs || sch.unevaluated_items.is_some())
                    && sch.num_items_evaluated < arr.len() =>
            {
                uneval.items = (sch.num_items_evaluated..arr.len()).collect();
            }
            _ => {}
        }
        uneval
    }

    fn merge(&mut self, other: &Uneval) {
        self.props.retain(|p| other.props.contains(p));
        self.items.retain(|i| other.items.contains(i));
    }
}

#[derive(Debug)]
struct Scope<'a> {
    sch: SchemaIndex,
    ref_kw: Option<&'static str>,
    vid: usize,
    parent: Option<&'a Self>,
}

impl Scope<'_> {
    const fn child<'x>(
        &'x self,
        sch: SchemaIndex,
        ref_kw: Option<&'static str>,
        vid: usize,
    ) -> Scope<'x> {
        Scope {
            sch,
            ref_kw,
            vid,
            parent: Some(self),
        }
    }

    fn check_cycle(&self) -> Option<&Scope<'_>> {
        let mut scope = self.parent;
        while let Some(scp) = scope {
            if scp.vid != self.vid {
                break;
            }
            if scp.sch == self.sch {
                return Some(scp);
            }
            scope = scp.parent;
        }
        None
    }
}

#[derive(Debug, Clone)]
pub enum InstanceToken<'v> {
    Prop(Cow<'v, str>),
    Item(usize),
}

impl From<String> for InstanceToken<'_> {
    fn from(prop: String) -> Self {
        InstanceToken::Prop(prop.into())
    }
}
impl<'v> From<&'v str> for InstanceToken<'v> {
    fn from(prop: &'v str) -> Self {
        InstanceToken::Prop(prop.into())
    }
}
impl From<usize> for InstanceToken<'_> {
    fn from(index: usize) -> Self {
        InstanceToken::Item(index)
    }
}

#[derive(Debug, Default)]
pub struct InstanceLocation<'v> {
    pub tokens: Vec<InstanceToken<'v>>,
}

impl InstanceLocation<'_> {
    fn clone_static(self) -> InstanceLocation<'static> {
        InstanceLocation {
            tokens: self
                .tokens
                .into_iter()
                .map(|t| match t {
                    InstanceToken::Prop(p) => InstanceToken::Prop(p.into_owned().into()),
                    InstanceToken::Item(i) => InstanceToken::Item(i),
                })
                .collect(),
        }
    }
}

impl Display for InstanceLocation<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for tok in &self.tokens {
            f.write_char('/')?;
            match tok {
                InstanceToken::Prop(s) => f.write_str(&escape(s))?,
                InstanceToken::Item(i) => write!(f, "{i}")?,
            }
        }
        Ok(())
    }
}

impl<'s> ValidationError<'s, '_> {
    pub(crate) fn clone_static(self) -> ValidationError<'s, 'static> {
        ValidationError {
            schema_url: self.schema_url,
            instance_location: self.instance_location.clone_static(),
            kind: self.kind.clone_static(),
            causes: self.causes.into_iter().map(Self::clone_static).collect(),
        }
    }
}

impl<'s> ErrorKind<'s, '_> {
    fn clone_static(self) -> ErrorKind<'s, 'static> {
        use ErrorKind::*;
        match self {
            AdditionalProperties { got } => AdditionalProperties {
                got: got.into_iter().map(|e| e.into_owned().into()).collect(),
            },
            Format { got, want, err } => Format {
                got: Cow::Owned(got.into_owned()),
                want,
                err,
            },
            Pattern { got, want } => Pattern {
                got: got.into_owned().into(),
                want,
            },
            Minimum { got, want } => Minimum {
                got: Cow::Owned(got.into_owned()),
                want,
            },
            Maximum { got, want } => Maximum {
                got: Cow::Owned(got.into_owned()),
                want,
            },
            ExclusiveMinimum { got, want } => ExclusiveMinimum {
                got: Cow::Owned(got.into_owned()),
                want,
            },
            ExclusiveMaximum { got, want } => ExclusiveMaximum {
                got: Cow::Owned(got.into_owned()),
                want,
            },
            MultipleOf { got, want } => MultipleOf {
                got: Cow::Owned(got.into_owned()),
                want,
            },
            Group => Group,
            Schema { url } => Schema { url },
            ContentSchema => ContentSchema,
            PropertyName { prop } => PropertyName { prop },
            Reference { kw, url } => Reference { kw, url },
            RefCycle {
                url,
                kw_loc1,
                kw_loc2,
            } => RefCycle {
                url,
                kw_loc1,
                kw_loc2,
            },
            FalseSchema => FalseSchema,
            Type { got, want } => Type { got, want },
            Enum { want } => Enum { want },
            Const { want } => Const { want },
            MinProperties { got, want } => MinProperties { got, want },
            MaxProperties { got, want } => MaxProperties { got, want },
            Required { want } => Required { want },
            Dependency { prop, missing } => Dependency { prop, missing },
            DependentRequired { prop, missing } => DependentRequired { prop, missing },
            MinItems { got, want } => MinItems { got, want },
            MaxItems { got, want } => MaxItems { got, want },
            Contains => Contains,
            MinContains { got, want } => MinContains { got, want },
            MaxContains { got, want } => MaxContains { got, want },
            UniqueItems { got } => UniqueItems { got },
            AdditionalItems { got } => AdditionalItems { got },
            MinLength { got, want } => MinLength { got, want },
            MaxLength { got, want } => MaxLength { got, want },
            ContentEncoding { want, err } => ContentEncoding { want, err },
            ContentMediaType { got, want, err } => ContentMediaType { got, want, err },
            Not => Not,
            AllOf => AllOf,
            AnyOf => AnyOf,
            OneOf(opt) => OneOf(opt),
        }
    }
}
