use crate::{LogQueryError, sim};
use nanocode_durability_core::{SqlDialect, StoreFuture};
use serde::{Deserialize, Serialize};
use std::time::Duration;

const IDENTIFIER_MAX_LEN: usize = 63;
const ALLOWED_LEADS: [&str; 5] = ["SELECT", "WITH", "VALUES", "TABLE", "EXPLAIN"];
const FORBIDDEN_KEYWORDS: &str = concat!(
    "INSERT UPDATE DELETE MERGE CREATE ALTER DROP TRUNCATE GRANT REVOKE COPY CALL DO ",
    "SET RESET LOCK VACUUM CLUSTER REINDEX LISTEN NOTIFY PREPARE EXECUTE DEALLOCATE BEGIN COMMIT"
);

fn invalid_setup(msg: impl Into<String>) -> LogQueryError {
    LogQueryError::InvalidSetup(msg.into())
}

fn rejected(msg: impl Into<String>) -> LogQueryError {
    LogQueryError::Rejected(msg.into())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueryBounds {
    pub statement_timeout: Duration,
    pub lock_timeout: Duration,
    pub idle_in_transaction: Duration,
    pub work_mem_kb: Option<u32>,
    pub max_rows: u32,
    pub max_bytes: u32,
}

impl Default for QueryBounds {
    fn default() -> Self {
        Self {
            statement_timeout: Duration::from_millis(5_000),
            lock_timeout: Duration::from_millis(500),
            idle_in_transaction: Duration::from_millis(5_000),
            work_mem_kb: Some(16_384),
            max_rows: 200,
            max_bytes: 131_072,
        }
    }
}

impl QueryBounds {
    pub fn validate(&self) -> Result<(), LogQueryError> {
        for (val, label, suffix) in [
            (
                self.statement_timeout.as_millis(),
                "statement_timeout",
                " ms",
            ),
            (self.lock_timeout.as_millis(), "lock_timeout", " ms"),
            (
                self.idle_in_transaction.as_millis(),
                "idle_in_transaction",
                " ms",
            ),
            (u128::from(self.max_rows), "max_rows", ""),
            (u128::from(self.max_bytes), "max_bytes", ""),
        ] {
            if val == 0 {
                return Err(invalid_setup(format!("{label} must be at least 1{suffix}")));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionSetup {
    pub role: Option<String>,
    pub search_path: Vec<String>,
    pub settings: Vec<(String, String)>,
}

impl SessionSetup {
    #[must_use]
    pub fn with_role(mut self, role: impl Into<String>) -> Self {
        self.role = Some(role.into());
        self
    }

    #[must_use]
    pub fn with_search_path(mut self, schemas: impl IntoIterator<Item = String>) -> Self {
        self.search_path = schemas.into_iter().collect();
        self
    }

    #[must_use]
    pub fn with_setting(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.settings.push((key.into(), value.into()));
        self
    }

    pub fn validate(&self) -> Result<(), LogQueryError> {
        for ident in self.role.iter().chain(&self.search_path) {
            validate_identifier(ident)?;
        }
        for (key, value) in &self.settings {
            validate_setting_key(key)?;
            if value.contains('\0') {
                return Err(invalid_setup("session setting value contains NUL byte"));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QueryContext<'a> {
    pub session_id: &'a str,
    pub root_session_id: Option<&'a str>,
    pub turn_id: Option<&'a str>,
    pub host_context: Option<&'a str>,
}

pub trait ReadPolicy: Send + Sync {
    fn session(&self, context: &QueryContext<'_>) -> Result<SessionSetup, LogQueryError>;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct AllowAll;

impl ReadPolicy for AllowAll {
    fn session(&self, _context: &QueryContext<'_>) -> Result<SessionSetup, LogQueryError> {
        Ok(SessionSetup::default())
    }
}

#[derive(Clone, Debug)]
pub struct StaticSetup {
    setup: SessionSetup,
}

impl StaticSetup {
    pub fn new(setup: SessionSetup) -> Result<Self, LogQueryError> {
        setup.validate()?;
        Ok(Self { setup })
    }
}

impl ReadPolicy for StaticSetup {
    fn session(&self, _context: &QueryContext<'_>) -> Result<SessionSetup, LogQueryError> {
        Ok(self.setup.clone())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TenantContext {
    pub role: Option<String>,
    pub search_path: Vec<String>,
    pub tenant: Option<String>,
    pub actor: Option<String>,
    pub exclude_kinds: Vec<String>,
    pub extra_settings: Vec<(String, String)>,
}

impl TenantContext {
    pub fn into_setup(self) -> Result<SessionSetup, LogQueryError> {
        let mut setup = SessionSetup {
            role: self.role,
            search_path: self.search_path,
            settings: Vec::new(),
        };
        if let Some(tenant) = self.tenant {
            setup.settings.push(("nanocode.tenant".to_owned(), tenant));
        }
        if let Some(actor) = self.actor {
            setup.settings.push(("nanocode.actor".to_owned(), actor));
        }
        if !self.exclude_kinds.is_empty() && !sim::mutated(sim::Mutation::SkipExclusion) {
            setup.settings.push((
                "nanocode.exclude_kinds".to_owned(),
                self.exclude_kinds.join(","),
            ));
        }
        setup.settings.extend(self.extra_settings);
        setup.validate()?;
        Ok(setup)
    }
}

pub struct TenantPolicy<F> {
    resolve: F,
}

impl<F> TenantPolicy<F>
where
    F: Fn(&QueryContext<'_>) -> Result<TenantContext, LogQueryError> + Send + Sync,
{
    #[must_use]
    pub const fn new(resolve: F) -> Self {
        Self { resolve }
    }
}

impl<F> ReadPolicy for TenantPolicy<F>
where
    F: Fn(&QueryContext<'_>) -> Result<TenantContext, LogQueryError> + Send + Sync,
{
    fn session(&self, context: &QueryContext<'_>) -> Result<SessionSetup, LogQueryError> {
        let mut tenant = (self.resolve)(context)?;
        if !context.session_id.is_empty() {
            tenant.extra_settings.push((
                "nanocode.current_scope".to_owned(),
                context.session_id.to_owned(),
            ));
        }
        tenant.into_setup()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    pub truncated: bool,
}

pub trait ReadOnlySql: Send + Sync {
    fn dialect(&self) -> SqlDialect;

    fn query<'a>(
        &'a self,
        setup: &'a SessionSetup,
        bounds: QueryBounds,
        sql: &'a str,
        params: &'a [&'a str],
    ) -> StoreFuture<'a, Result<QueryResult, LogQueryError>>;
}

pub fn validate_identifier(ident: &str) -> Result<(), LogQueryError> {
    let bytes = ident.as_bytes();
    if bytes.is_empty() || bytes.len() > IDENTIFIER_MAX_LEN {
        return Err(invalid_setup(format!(
            "identifier length out of range: {ident:?}"
        )));
    }
    if !(bytes[0].is_ascii_alphabetic() || bytes[0] == b'_') {
        return Err(invalid_setup(format!(
            "identifier must start with ascii letter or underscore: {ident:?}"
        )));
    }
    if !bytes[1..]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
    {
        return Err(invalid_setup(format!(
            "identifier contains invalid character: {ident:?}"
        )));
    }
    Ok(())
}

pub fn quote_identifier(ident: &str) -> Result<String, LogQueryError> {
    validate_identifier(ident)?;
    Ok(format!("\"{ident}\""))
}

fn validate_setting_key(key: &str) -> Result<(), LogQueryError> {
    if key.is_empty() || key.len() > IDENTIFIER_MAX_LEN * 2 {
        return Err(invalid_setup(format!(
            "setting key length out of range: {key:?}"
        )));
    }
    key.split('.').try_for_each(validate_identifier)
}

pub fn validate_readonly_sql(sql: &str) -> Result<(), LogQueryError> {
    if sim::mutated(sim::Mutation::AllowWrite) {
        return Ok(());
    }
    if sql.contains('\0') {
        return Err(rejected("sql contains NUL byte"));
    }
    let tokens = scan_tokens(sql)?;
    let Some((first_text, first_quoted)) = tokens.first() else {
        return Err(rejected("empty sql statement"));
    };
    let lead = first_text.to_ascii_uppercase();
    if *first_quoted || !ALLOWED_LEADS.contains(&lead.as_str()) {
        return Err(rejected(format!(
            "statement must start with SELECT, WITH, VALUES, TABLE, or EXPLAIN, got {lead}"
        )));
    }
    if lead == "EXPLAIN" && explain_has_analyze(&tokens) {
        return Err(rejected(
            "EXPLAIN ANALYZE is not allowed in read-only query mode",
        ));
    }
    for (text, quoted) in &tokens {
        if text.eq_ignore_ascii_case("set_config") {
            return Err(rejected("set_config is not allowed in read-only queries"));
        }
        if !*quoted {
            let upper = text.to_ascii_uppercase();
            if FORBIDDEN_KEYWORDS.split(' ').any(|kw| kw == upper) {
                return Err(rejected(format!(
                    "keyword {upper} is not allowed in read-only queries"
                )));
            }
        }
    }
    Ok(())
}

fn explain_has_analyze(tokens: &[(String, bool)]) -> bool {
    for (text, quoted) in tokens.iter().skip(1) {
        if !*quoted
            && ALLOWED_LEADS[..4]
                .iter()
                .any(|kw| text.eq_ignore_ascii_case(kw))
        {
            break;
        }
        if text.eq_ignore_ascii_case("ANALYZE") || text.eq_ignore_ascii_case("ANALYSE") {
            return true;
        }
    }
    false
}

fn scan_tokens(sql: &str) -> Result<Vec<(String, bool)>, LogQueryError> {
    let bytes = sql.as_bytes();
    let (mut index, mut tokens, mut saw_semicolon) = (0usize, Vec::new(), false);
    while let Some(&byte) = bytes.get(index) {
        if byte.is_ascii_whitespace() {
            index += 1;
            continue;
        }
        if byte == b'-' && bytes.get(index + 1) == Some(&b'-') {
            index = bytes[index + 2..]
                .iter()
                .position(|&b| b == b'\n')
                .map_or(bytes.len(), |pos| index + 3 + pos);
            continue;
        }
        if byte == b'/' && bytes.get(index + 1) == Some(&b'*') {
            index = skip_block_comment(bytes, index + 2)?;
            continue;
        }
        if saw_semicolon {
            return Err(rejected("multiple sql statements are not allowed"));
        }
        match byte {
            b';' => {
                saw_semicolon = true;
                index += 1;
            }
            b'e' | b'E' if bytes.get(index + 1) == Some(&b'\'') => {
                index = scan_quoted(bytes, index + 1, b'\'', true, None)?;
            }
            b'\'' => index = scan_quoted(bytes, index, b'\'', false, None)?,
            b'"' => {
                let mut text = String::new();
                index = scan_quoted(bytes, index, b'"', false, Some(&mut text))?;
                tokens.push((text, true));
            }
            b'$' if let Some(next) = skip_dollar_quoted(bytes, index)? => index = next,
            b if b.is_ascii_alphabetic() || b == b'_' => {
                let end = bytes[index..]
                    .iter()
                    .position(|ch| !(ch.is_ascii_alphanumeric() || *ch == b'_'))
                    .map_or(bytes.len(), |pos| index + pos);
                if let Some(word) = sql.get(index..end) {
                    tokens.push((word.to_owned(), false));
                }
                index = end;
            }
            _ => index += 1,
        }
    }
    Ok(tokens)
}

fn skip_block_comment(bytes: &[u8], mut index: usize) -> Result<usize, LogQueryError> {
    let mut depth = 1u32;
    while let Some(&byte) = bytes.get(index) {
        match (byte, bytes.get(index + 1)) {
            (b'/', Some(&b'*')) => {
                depth += 1;
                index += 2;
            }
            (b'*', Some(&b'/')) => {
                depth -= 1;
                index += 2;
                if depth == 0 {
                    return Ok(index);
                }
            }
            _ => index += 1,
        }
    }
    Err(rejected("unterminated block comment"))
}

fn scan_quoted(
    bytes: &[u8],
    start: usize,
    quote: u8,
    escape: bool,
    mut out: Option<&mut String>,
) -> Result<usize, LogQueryError> {
    let mut index = start + 1;
    while let Some(&byte) = bytes.get(index) {
        if escape && byte == b'\\' && bytes.get(index + 1).is_some() {
            index += 2;
            continue;
        }
        if byte == quote {
            if bytes.get(index + 1) == Some(&quote) {
                if let Some(buf) = out.as_deref_mut() {
                    buf.push(char::from(quote));
                }
                index += 2;
                continue;
            }
            return Ok(index + 1);
        }
        if let Some(buf) = out.as_deref_mut() {
            buf.push(char::from(byte));
        }
        index += 1;
    }
    Err(rejected("unterminated quoted literal"))
}

fn skip_dollar_quoted(bytes: &[u8], start: usize) -> Result<Option<usize>, LogQueryError> {
    let mut end = start + 1;
    while let Some(&byte) = bytes.get(end) {
        if byte == b'$' {
            let tag = &bytes[start..=end];
            return bytes[end + 1..]
                .windows(tag.len())
                .position(|window| window == tag)
                .map(|pos| Some(end + 1 + pos + tag.len()))
                .ok_or_else(|| rejected("unterminated dollar-quoted literal"));
        }
        if !(byte.is_ascii_alphanumeric() || byte == b'_') {
            return Ok(None);
        }
        end += 1;
    }
    Ok(None)
}
