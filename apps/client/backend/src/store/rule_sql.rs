//! Compiles a [`MailQueryRule`] into a SQL condition over `app_view_messages`
//! aliased `m`, with `app_view_message_mailboxes`, `app_view_message_keywords`,
//! and `app_message_fts` for membership and body search.
//!
//! Every value the rule carries is bound as a parameter; the SQL text is
//! built from fixed fragments only. Which operators a field accepts is decided
//! once, by [`field_spec`], the schema the rule editor is generated from; the
//! compilers below only say how each operator becomes SQL.
//!
//! @spec docs/backend/L1-backend#8-query-evaluation

use std::sync::Arc;

use posthaste_domain_model::{
    field_spec, DateUnit, DateValue, MailQueryCondition, MailQueryField, MailQueryGroup,
    MailQueryGroupOperator, MailQueryOperator, MailQueryRule, MailQueryRuleNode, MailQueryValue,
};
use posthaste_vocab::{Keyword, Timestamp};
use regex::Regex;
use rusqlite::functions::FunctionFlags;
use rusqlite::types::Value;
use rusqlite::Connection;

use super::{fts, AppStoreError};

/// The `mailboxRole` value that scopes a rule to the outbox: authored
/// messages held, sending, or uncertain. It is a scope of the authored view
/// and never a provider role.
pub const OUTBOX_SCOPE: &str = "outbox";

/// Deepest group nesting a rule may have.
const MAX_RULE_DEPTH: usize = 32;

/// The key of a message row, matched against the membership views.
const MESSAGE_KEY: &str = "(m.account_id, m.message_id, m.kind)";
const KEYWORDS: &str = "app_view_message_keywords";
const MAILBOXES: &str = "app_view_message_mailboxes";
const FROM_NAME: &str = "addr_name(json_extract(m.from_json, '$[0]'))";
const FROM_EMAIL: &str = "addr_email(json_extract(m.from_json, '$[0]'))";

/// The sort key of the `From` column: the first sender's name, else email.
pub(super) const FROM_SORT_KEY: &str =
    "LOWER(COALESCE(addr_name(json_extract(m.from_json, '$[0]')), \
     addr_email(json_extract(m.from_json, '$[0]')), ''))";

/// Numbered parameters of one statement, so a fragment's place in the SQL
/// text does not decide its binding and one value can be used twice.
#[derive(Default)]
pub(super) struct SqlParams {
    values: Vec<Value>,
}

impl SqlParams {
    /// Binds a value and returns its placeholder, `?N`.
    pub(super) fn bind(&mut self, value: impl Into<Value>) -> String {
        self.values.push(value.into());
        format!("?{}", self.values.len())
    }

    pub(super) fn into_values(self) -> Vec<Value> {
        self.values
    }
}

/// The source name of row `m`: its account's entry in the JSON object bound
/// to `names`, else the account id.
pub(super) fn source_name_sql(names: &str) -> String {
    format!(
        "COALESCE((SELECT entry.value FROM json_each({names}) entry \
         WHERE entry.key = m.account_id), m.account_id)"
    )
}

/// Whether row `m` is among the rows of a membership view that match
/// `predicate`, as 1 or 0. The subquery runs once per statement and is
/// probed per row. With an account `scope` it reads that account's rows only.
///
/// The `CASE` makes the answer two-valued. A bare `IN` is three-valued, and
/// wherever its NULL matters (under `NOT`, or read as a value) SQLite scans
/// the whole list for NULLs on every miss, which is quadratic over a mailbox.
fn member_sql(view: &str, scope: Option<&str>, predicate: &str) -> String {
    let scope = scope.map_or_else(String::new, |account| {
        format!("account_id = {account} AND ")
    });
    format!(
        "CASE WHEN {MESSAGE_KEY} IN (SELECT account_id, message_id, kind \
         FROM {view} WHERE {scope}({predicate})) THEN 1 ELSE 0 END"
    )
}

/// Whether row `m` carries `keyword`, a fixed system keyword, as 1 or 0.
pub(super) fn has_keyword_sql(keyword: &'static str, scope: Option<&str>) -> String {
    member_sql(KEYWORDS, scope, &format!("keyword = '{keyword}'"))
}

/// A compiled rule.
pub(super) struct CompiledRule {
    /// The SQL condition over row `m`.
    pub(super) condition: String,
    /// The placeholder of the one account every matching row belongs to,
    /// when the rule names one.
    pub(super) account: Option<String>,
}

/// What every condition of one rule is compiled against.
struct Context<'a> {
    /// The placeholder of the account-name object (see [`source_name_sql`]).
    names: &'a str,
    /// The placeholder of the rule's account scope, if it has one.
    account: Option<String>,
}

/// Compiles `rule`. `names` is the placeholder of the account-name object
/// (see [`source_name_sql`]).
pub(super) fn compile_rule(
    rule: &MailQueryRule,
    names: &str,
    params: &mut SqlParams,
) -> Result<CompiledRule, AppStoreError> {
    let context = Context {
        names,
        account: account_scope(&rule.root).map(|account| params.bind(account.to_string())),
    };
    let condition = compile_group(&rule.root, &context, params, 0)?;
    Ok(CompiledRule {
        condition,
        account: context.account,
    })
}

/// The account a rule is confined to: a plain `sourceId equals` directly in
/// a root that requires all of its nodes. Every row the rule matches is then
/// in that account, so its membership subqueries need not read any other.
fn account_scope(root: &MailQueryGroup) -> Option<&str> {
    if root.negated || root.operator != MailQueryGroupOperator::All {
        return None;
    }
    root.nodes.iter().find_map(|node| match node {
        MailQueryRuleNode::Condition(MailQueryCondition {
            field: MailQueryField::SourceId,
            operator: MailQueryOperator::Equals,
            negated: false,
            value: MailQueryValue::String(account),
        }) => Some(account.as_str()),
        _ => None,
    })
}

fn compile_group(
    group: &MailQueryGroup,
    context: &Context<'_>,
    params: &mut SqlParams,
    depth: usize,
) -> Result<String, AppStoreError> {
    if depth > MAX_RULE_DEPTH {
        return Err(invalid(format!(
            "rule groups nest deeper than {MAX_RULE_DEPTH}"
        )));
    }
    let combined = if group.nodes.is_empty() {
        "1 = 1".to_string()
    } else {
        let joiner = match group.operator {
            MailQueryGroupOperator::All => " AND ",
            MailQueryGroupOperator::Any => " OR ",
        };
        let mut parts = Vec::with_capacity(group.nodes.len());
        for node in &group.nodes {
            let fragment = match node {
                MailQueryRuleNode::Group(inner) => {
                    compile_group(inner, context, params, depth + 1)?
                }
                MailQueryRuleNode::Condition(condition) => {
                    compile_condition(condition, context, params)?
                }
            };
            parts.push(format!("({fragment})"));
        }
        parts.join(joiner)
    };
    Ok(negate_if(group.negated, combined))
}

fn compile_condition(
    condition: &MailQueryCondition,
    context: &Context<'_>,
    params: &mut SqlParams,
) -> Result<String, AppStoreError> {
    use MailQueryField as F;

    let scope = context.account.as_deref();
    if !field_spec(condition.field)
        .operators
        .contains(&condition.operator)
    {
        return Err(unsupported(condition));
    }
    let fragment = match condition.field {
        F::SourceId => exact("m.account_id", condition, params)?,
        F::SourceName => text(&source_name_sql(context.names), condition, params)?,
        F::MessageId => exact("m.message_id", condition, params)?,
        // A conversation is its thread.
        F::ThreadId | F::ConversationId => exact("m.thread_id", condition, params)?,
        F::FromName => text(FROM_NAME, condition, params)?,
        F::FromEmail => text(FROM_EMAIL, condition, params)?,
        F::To => recipients("m.to_json", condition, params)?,
        F::Subject => text("m.subject", condition, params)?,
        F::Preview => text("m.preview", condition, params)?,
        F::Body => body(condition, params)?,
        F::ReceivedAt => date("m.date", condition, params)?,
        F::Size => number("m.size", condition, params)?,
        F::IsRead => flag(&has_keyword_sql("$seen", scope), condition)?,
        F::IsFlagged => flag(&has_keyword_sql("$flagged", scope), condition)?,
        F::HasAttachment => flag("m.has_attachment", condition)?,
        F::MailboxId => member_sql(MAILBOXES, scope, &exact("mailbox_id", condition, params)?),
        F::MailboxRole => member_sql(MAILBOXES, scope, &exact("role", condition, params)?),
        F::MailboxName => member_sql(
            MAILBOXES,
            scope,
            &format!(
                "name IS NOT NULL AND ({})",
                text("name", condition, params)?
            ),
        ),
        F::Keyword => member_sql(
            KEYWORDS,
            scope,
            &exact("keyword", &canonical_keywords(condition), params)?,
        ),
    };
    Ok(negate_if(condition.negated, fragment))
}

/// `equals` and `in` against an identifier column.
fn exact(
    column: &str,
    condition: &MailQueryCondition,
    params: &mut SqlParams,
) -> Result<String, AppStoreError> {
    match condition.operator {
        MailQueryOperator::Equals => {
            let value = params.bind(string_value(condition)?.to_string());
            Ok(format!("{column} = {value}"))
        }
        MailQueryOperator::In => Ok(in_list(column, strings_value(condition)?, params)),
        _ => Err(unsupported(condition)),
    }
}

/// The text operators against a free-text expression; NULL reads as empty.
/// `contains`, `beginsWith`, and `endsWith` ignore ASCII case and match
/// `%` and `_` literally.
fn text(
    expression: &str,
    condition: &MailQueryCondition,
    params: &mut SqlParams,
) -> Result<String, AppStoreError> {
    let column = format!("COALESCE({expression}, '')");
    match condition.operator {
        MailQueryOperator::Equals => {
            let value = params.bind(string_value(condition)?.to_string());
            Ok(format!("{column} = {value}"))
        }
        MailQueryOperator::Contains
        | MailQueryOperator::BeginsWith
        | MailQueryOperator::EndsWith => {
            let pattern = params.bind(like_pattern(condition)?);
            Ok(format!("LOWER({column}) LIKE {pattern} ESCAPE '\\'"))
        }
        MailQueryOperator::Regex => {
            let pattern = params.bind(string_value(condition)?.to_string());
            Ok(format!("{column} REGEXP {pattern}"))
        }
        MailQueryOperator::In => Ok(in_list(&column, strings_value(condition)?, params)),
        _ => Err(unsupported(condition)),
    }
}

/// The text operators against a JSON array of display addresses: a recipient
/// matches by its email for `equals` and `in`, and by its email or its name
/// for the pattern operators.
fn recipients(
    column: &str,
    condition: &MailQueryCondition,
    params: &mut SqlParams,
) -> Result<String, AppStoreError> {
    const EMAIL: &str = "COALESCE(addr_email(entry.value), '')";
    const NAME: &str = "COALESCE(addr_name(entry.value), '')";
    let predicate = match condition.operator {
        MailQueryOperator::Equals => {
            let value = params.bind(string_value(condition)?.to_string());
            format!("{EMAIL} = {value}")
        }
        MailQueryOperator::Contains
        | MailQueryOperator::BeginsWith
        | MailQueryOperator::EndsWith => {
            let pattern = params.bind(like_pattern(condition)?);
            format!(
                "LOWER({EMAIL}) LIKE {pattern} ESCAPE '\\' \
                 OR LOWER({NAME}) LIKE {pattern} ESCAPE '\\'"
            )
        }
        MailQueryOperator::Regex => {
            let pattern = params.bind(string_value(condition)?.to_string());
            format!("{EMAIL} REGEXP {pattern} OR {NAME} REGEXP {pattern}")
        }
        MailQueryOperator::In => in_list(EMAIL, strings_value(condition)?, params),
        _ => return Err(unsupported(condition)),
    };
    Ok(format!(
        "EXISTS (SELECT 1 FROM json_each({column}) entry WHERE {predicate})"
    ))
}

/// `contains` against the full-text index: the value's tokens as a phrase,
/// the last one a prefix. Only cached bodies of remote messages are indexed.
fn body(condition: &MailQueryCondition, params: &mut SqlParams) -> Result<String, AppStoreError> {
    if condition.operator != MailQueryOperator::Contains {
        return Err(unsupported(condition));
    }
    let Some(expression) = fts::match_phrase("body_text", string_value(condition)?) else {
        return Ok("1 = 0".to_string());
    };
    let expression = params.bind(expression);
    // Two-valued for the same reason as `member_sql`.
    Ok(format!(
        "CASE WHEN m.kind = 'remote' AND (m.account_id, m.message_id) IN (\
         SELECT account_id, provider_id FROM app_message_fts \
         WHERE app_message_fts MATCH {expression}) THEN 1 ELSE 0 END"
    ))
}

/// The ordered comparisons against an RFC 3339 text column. A relative bound
/// is resolved against SQLite's clock when the query runs, so it rolls.
fn date(
    column: &str,
    condition: &MailQueryCondition,
    params: &mut SqlParams,
) -> Result<String, AppStoreError> {
    let comparator = comparator(condition)?;
    match &condition.value {
        MailQueryValue::String(value) | MailQueryValue::Date(DateValue::Absolute { value }) => {
            let bound = params.bind(canonical_date_bound(value));
            Ok(format!("{column} {comparator} {bound}"))
        }
        MailQueryValue::Date(DateValue::Relative { amount, unit }) => {
            let modifier = match unit {
                DateUnit::Minutes => format!("-{amount} minutes"),
                DateUnit::Hours => format!("-{amount} hours"),
                DateUnit::Days => format!("-{amount} days"),
                // SQLite has no `weeks` modifier.
                DateUnit::Weeks => format!("-{} days", u64::from(*amount) * 7),
                DateUnit::Months => format!("-{amount} months"),
            };
            let modifier = params.bind(modifier);
            Ok(format!(
                "datetime({column}) {comparator} datetime('now', {modifier})"
            ))
        }
        _ => Err(invalid(format!(
            "expected a date value for field {:?}",
            condition.field
        ))),
    }
}

/// The ordered comparisons against an integer column. The wire value is the
/// number as a string.
fn number(
    column: &str,
    condition: &MailQueryCondition,
    params: &mut SqlParams,
) -> Result<String, AppStoreError> {
    let comparator = comparator(condition)?;
    let raw = string_value(condition)?;
    let number = raw.trim().parse::<i64>().map_err(|_| {
        invalid(format!(
            "expected an integer for field {:?}, got {raw:?}",
            condition.field
        ))
    })?;
    let bound = params.bind(number);
    Ok(format!("{column} {comparator} {bound}"))
}

/// `equals` against a boolean: `predicate` itself, or its negation.
fn flag(predicate: &str, condition: &MailQueryCondition) -> Result<String, AppStoreError> {
    if condition.operator != MailQueryOperator::Equals {
        return Err(unsupported(condition));
    }
    match &condition.value {
        MailQueryValue::Bool(expected) => Ok(negate_if(!expected, predicate.to_string())),
        _ => Err(invalid(format!(
            "expected a boolean for field {:?}",
            condition.field
        ))),
    }
}

fn comparator(condition: &MailQueryCondition) -> Result<&'static str, AppStoreError> {
    match condition.operator {
        MailQueryOperator::Lt => Ok("<"),
        MailQueryOperator::Gt => Ok(">"),
        MailQueryOperator::Le => Ok("<="),
        MailQueryOperator::Ge => Ok(">="),
        _ => Err(unsupported(condition)),
    }
}

fn in_list(column: &str, values: &[String], params: &mut SqlParams) -> String {
    if values.is_empty() {
        return "1 = 0".to_string();
    }
    let placeholders: Vec<String> = values
        .iter()
        .map(|value| params.bind(value.clone()))
        .collect();
    format!("{column} IN ({})", placeholders.join(", "))
}

/// The LIKE pattern of a pattern operator, lowercased, with the value's own
/// `%`, `_`, and `\` escaped.
fn like_pattern(condition: &MailQueryCondition) -> Result<String, AppStoreError> {
    let mut escaped = String::new();
    for ch in string_value(condition)?.to_lowercase().chars() {
        if matches!(ch, '\\' | '%' | '_') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    match condition.operator {
        MailQueryOperator::Contains => Ok(format!("%{escaped}%")),
        MailQueryOperator::BeginsWith => Ok(format!("{escaped}%")),
        MailQueryOperator::EndsWith => Ok(format!("%{escaped}")),
        _ => Err(unsupported(condition)),
    }
}

/// Keywords are stored in canonical form, so a queried keyword is compared in
/// that form. A value that is not a valid keyword matches nothing as it is.
fn canonical_keywords(condition: &MailQueryCondition) -> MailQueryCondition {
    let canonical = |value: &String| {
        Keyword::new(value).map_or_else(|_| value.clone(), |keyword| keyword.to_string())
    };
    let value = match &condition.value {
        MailQueryValue::String(value) => MailQueryValue::String(canonical(value)),
        MailQueryValue::Strings(values) => {
            MailQueryValue::Strings(values.iter().map(canonical).collect())
        }
        other => other.clone(),
    };
    MailQueryCondition {
        value,
        ..condition.clone()
    }
}

/// The stored form of an absolute date bound. Dates compare as text, so a
/// bound is comparable only in the canonical UTC form. A value that is not an
/// instant, such as a bare date, is kept and compares as a prefix.
fn canonical_date_bound(raw: &str) -> String {
    raw.parse::<Timestamp>()
        .map_or_else(|_| raw.to_string(), |instant| instant.to_string())
}

fn string_value(condition: &MailQueryCondition) -> Result<&str, AppStoreError> {
    match &condition.value {
        MailQueryValue::String(value) => Ok(value),
        _ => Err(invalid(format!(
            "expected a string for field {:?}",
            condition.field
        ))),
    }
}

fn strings_value(condition: &MailQueryCondition) -> Result<&[String], AppStoreError> {
    match &condition.value {
        MailQueryValue::Strings(values) => Ok(values),
        _ => Err(invalid(format!(
            "expected a list of strings for field {:?}",
            condition.field
        ))),
    }
}

fn negate_if(negated: bool, fragment: String) -> String {
    if negated {
        format!("NOT ({fragment})")
    } else {
        fragment
    }
}

fn unsupported(condition: &MailQueryCondition) -> AppStoreError {
    invalid(format!(
        "unsupported operator {:?} for field {:?}",
        condition.operator, condition.field
    ))
}

fn invalid(message: String) -> AppStoreError {
    AppStoreError::InvalidQuery(message)
}

/// Registers `regexp(pattern, text)`, which SQLite calls for `text REGEXP
/// pattern` and does not ship. The compiled pattern is cached per statement.
/// A pattern that does not compile fails the query; NULL text never matches.
pub(super) fn register_regexp(connection: &Connection) -> rusqlite::Result<()> {
    connection.create_scalar_function(
        "regexp",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let pattern: Arc<Regex> = ctx.get_or_create_aux(
                0,
                |value| -> Result<_, Box<dyn std::error::Error + Send + Sync + 'static>> {
                    Ok(Regex::new(value.as_str()?)?)
                },
            )?;
            let text = ctx.get_raw(1).as_str_or_null()?;
            Ok(text.is_some_and(|text| pattern.is_match(text)))
        },
    )
}

#[cfg(test)]
mod tests {
    use posthaste_domain_model::{QueryValueType, ALL_QUERY_FIELDS};

    use super::*;

    const ALL_OPERATORS: [MailQueryOperator; 10] = [
        MailQueryOperator::Equals,
        MailQueryOperator::In,
        MailQueryOperator::Contains,
        MailQueryOperator::BeginsWith,
        MailQueryOperator::EndsWith,
        MailQueryOperator::Regex,
        MailQueryOperator::Lt,
        MailQueryOperator::Gt,
        MailQueryOperator::Le,
        MailQueryOperator::Ge,
    ];

    fn sample_value(value_type: QueryValueType, operator: MailQueryOperator) -> MailQueryValue {
        match value_type {
            QueryValueType::Bool => MailQueryValue::Bool(true),
            QueryValueType::Date => MailQueryValue::Date(DateValue::Absolute {
                value: "2026-07-06T00:00:00Z".to_string(),
            }),
            QueryValueType::Number => MailQueryValue::String("100".to_string()),
            QueryValueType::Text => match operator {
                MailQueryOperator::In => MailQueryValue::Strings(vec!["x".to_string()]),
                _ => MailQueryValue::String("x".to_string()),
            },
        }
    }

    fn compile(condition: MailQueryCondition) -> Result<(String, Vec<Value>), AppStoreError> {
        let mut params = SqlParams::default();
        let names = params.bind("{}".to_string());
        let context = Context {
            names: &names,
            account: None,
        };
        let sql = compile_condition(&condition, &context, &mut params)?;
        Ok((sql, params.into_values()))
    }

    fn condition(
        field: MailQueryField,
        operator: MailQueryOperator,
        value: &str,
    ) -> MailQueryRuleNode {
        MailQueryRuleNode::Condition(MailQueryCondition {
            field,
            operator,
            negated: false,
            value: MailQueryValue::String(value.to_string()),
        })
    }

    fn rule(operator: MailQueryGroupOperator, nodes: Vec<MailQueryRuleNode>) -> MailQueryRule {
        MailQueryRule {
            root: MailQueryGroup {
                operator,
                negated: false,
                nodes,
            },
        }
    }

    /// A rule that requires one account reads only that account's
    /// memberships; any other rule reads them all.
    #[test]
    fn a_rule_confined_to_an_account_scopes_its_membership_subqueries() {
        let in_account = condition(MailQueryField::SourceId, MailQueryOperator::Equals, "a1");
        let in_inbox = condition(
            MailQueryField::MailboxId,
            MailQueryOperator::Equals,
            "inbox",
        );

        let mut params = SqlParams::default();
        let confined = compile_rule(
            &rule(
                MailQueryGroupOperator::All,
                vec![in_account.clone(), in_inbox.clone()],
            ),
            "?0",
            &mut params,
        )
        .unwrap();
        assert_eq!(confined.account.as_deref(), Some("?1"));
        assert!(
            confined.condition.contains(
                "FROM app_view_message_mailboxes WHERE account_id = ?1 AND (mailbox_id = ?3)"
            ),
            "{}",
            confined.condition
        );
        assert_eq!(params.into_values()[0], Value::Text("a1".to_string()));

        let mut negated_root = rule(
            MailQueryGroupOperator::All,
            vec![in_account.clone(), in_inbox.clone()],
        );
        negated_root.root.negated = true;
        let MailQueryRuleNode::Condition(mut excluded) = in_account.clone() else {
            unreachable!();
        };
        excluded.negated = true;
        for unconfined in [
            rule(
                MailQueryGroupOperator::Any,
                vec![in_account, in_inbox.clone()],
            ),
            negated_root,
            rule(
                MailQueryGroupOperator::All,
                vec![MailQueryRuleNode::Condition(excluded), in_inbox.clone()],
            ),
            rule(MailQueryGroupOperator::All, vec![in_inbox]),
        ] {
            let mut params = SqlParams::default();
            let compiled = compile_rule(&unconfined, "?0", &mut params).unwrap();
            assert_eq!(compiled.account, None, "{unconfined:?}");
            assert!(
                compiled
                    .condition
                    .contains("FROM app_view_message_mailboxes WHERE (mailbox_id = "),
                "{}",
                compiled.condition
            );
        }
    }

    /// Every operator the schema allows for a field compiles, and every other
    /// operator is refused, so the rule editor cannot offer one that fails.
    #[test]
    fn the_compiler_accepts_exactly_the_schemas_operators() {
        for &field in ALL_QUERY_FIELDS {
            let spec = field_spec(field);
            for operator in ALL_OPERATORS {
                let compiled = compile(MailQueryCondition {
                    field,
                    operator,
                    negated: false,
                    value: sample_value(spec.value_type, operator),
                });
                assert_eq!(
                    compiled.is_ok(),
                    spec.operators.contains(&operator),
                    "field {field:?} operator {operator:?}: {compiled:?}"
                );
            }
        }
    }

    /// No value reaches the SQL text, whatever it contains.
    #[test]
    fn values_are_bound_never_spliced() {
        let hostile = "x'; DROP TABLE base_messages; --";
        for &field in ALL_QUERY_FIELDS {
            let spec = field_spec(field);
            if spec.value_type != QueryValueType::Text {
                continue;
            }
            for &operator in spec.operators {
                let value = match operator {
                    MailQueryOperator::In => MailQueryValue::Strings(vec![hostile.to_string()]),
                    _ => MailQueryValue::String(hostile.to_string()),
                };
                let (sql, _) = compile(MailQueryCondition {
                    field,
                    operator,
                    negated: false,
                    value,
                })
                .unwrap();
                assert!(
                    !sql.contains("DROP"),
                    "field {field:?} operator {operator:?}: {sql}"
                );
            }
        }
    }

    #[test]
    fn a_pattern_escapes_like_wildcards() {
        let (sql, params) = compile(MailQueryCondition {
            field: MailQueryField::Subject,
            operator: MailQueryOperator::Contains,
            negated: true,
            value: MailQueryValue::String("50%_Off\\".to_string()),
        })
        .unwrap();
        assert_eq!(
            sql,
            "NOT (LOWER(COALESCE(m.subject, '')) LIKE ?2 ESCAPE '\\')"
        );
        assert_eq!(params[1], Value::Text("%50\\%\\_off\\\\%".to_string()));
    }

    #[test]
    fn a_wrongly_typed_value_is_an_invalid_query() {
        for (field, operator, value) in [
            (
                MailQueryField::IsRead,
                MailQueryOperator::Equals,
                MailQueryValue::String("yes".to_string()),
            ),
            (
                MailQueryField::Size,
                MailQueryOperator::Gt,
                MailQueryValue::String("big".to_string()),
            ),
            (
                MailQueryField::Subject,
                MailQueryOperator::In,
                MailQueryValue::String("one".to_string()),
            ),
            (
                MailQueryField::ReceivedAt,
                MailQueryOperator::Lt,
                MailQueryValue::Bool(true),
            ),
        ] {
            let compiled = compile(MailQueryCondition {
                field,
                operator,
                negated: false,
                value,
            });
            assert!(
                matches!(compiled, Err(AppStoreError::InvalidQuery(_))),
                "field {field:?}: {compiled:?}"
            );
        }
    }

    #[test]
    fn a_rule_nested_too_deeply_is_refused() {
        let mut group = MailQueryGroup {
            operator: MailQueryGroupOperator::All,
            negated: false,
            nodes: Vec::new(),
        };
        for _ in 0..=MAX_RULE_DEPTH {
            group = MailQueryGroup {
                operator: MailQueryGroupOperator::Any,
                negated: false,
                nodes: vec![MailQueryRuleNode::Group(group)],
            };
        }
        let mut params = SqlParams::default();
        let compiled = compile_rule(&MailQueryRule { root: group }, "?1", &mut params);
        assert!(matches!(compiled, Err(AppStoreError::InvalidQuery(_))));
    }

    #[test]
    fn a_date_bound_is_compared_in_canonical_utc() {
        assert_eq!(
            canonical_date_bound("2026-03-01T12:00:00+02:00"),
            "2026-03-01T10:00:00.000Z"
        );
        assert_eq!(canonical_date_bound("2026-03-01"), "2026-03-01");
    }
}
