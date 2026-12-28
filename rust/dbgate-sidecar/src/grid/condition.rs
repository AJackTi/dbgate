//! Port of evaluateCondition from dbgate-sqltree. Filters used here are not evaluated in the database, so they have
//! semantics of JS operators.

use std::cmp::Ordering;

use memchr::memchr2;

use super::value::{js_trim, loose_equals, relational_compare, Fields, Js, Res, Unsupported};

pub enum Expression {
    Column(String),
    /// Value of the current column of `AnyColumn`
    Placeholder,
    Constant(Js<'static>),
}

pub enum Operator {
    Equal,
    NotEqual,
    Less,
    LessOrEqual,
    Greater,
    GreaterOrEqual,
}

pub enum Condition {
    Binary(Operator, Expression, Expression),
    IsNull(Expression),
    IsEmpty(Expression),
    Like(Expression, Expression),
    ConstantLike(Expression, LikePattern),
    In(Expression, Vec<Js<'static>>),
    And(Vec<Condition>),
    Or(Vec<Condition>),
    Not(Box<Condition>),
    AnyColumn(Box<Condition>),
}

struct Compiler {
    has_placeholder: bool,
}

fn array_items(token: Option<&str>) -> Res<Vec<&str>> {
    let items: Vec<&serde_json::value::RawValue> =
        serde_json::from_str(token.ok_or(Unsupported)?).map_err(|_| Unsupported)?;
    Ok(items.into_iter().map(|x| x.get()).collect())
}

fn text_property(fields: &Fields, name: &str) -> Res<String> {
    match fields.get(name)? {
        Js::Str(text) => Ok(text.into_owned()),
        _ => Err(Unsupported),
    }
}

fn contains_null(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => true,
        serde_json::Value::Array(items) => items.iter().any(contains_null),
        serde_json::Value::Object(items) => items.values().any(contains_null),
        _ => false,
    }
}

impl Compiler {
    fn expression(&self, token: Option<&str>) -> Res<Expression> {
        let mut fields = Fields::default();
        fields.read(token.ok_or(Unsupported)?)?;
        let constant = |x: Js| Expression::Constant(x.into_owned());
        Ok(match text_property(&fields, "exprType")?.as_str() {
            "column" => Expression::Column(text_property(&fields, "columnName")?),
            "placeholder" if self.has_placeholder => Expression::Placeholder,
            "value" => constant(fields.get("value")?),
            "raw" => constant(fields.get("sql")?),
            "call" | "methodCall" | "transform" => constant(Js::Null),
            _ => return Err(Unsupported),
        })
    }

    fn conditions(&self, token: Option<&str>) -> Res<Vec<Condition>> {
        let items = array_items(token)?;
        items.into_iter().map(|x| self.condition(Some(x))).collect()
    }

    fn condition(&self, token: Option<&str>) -> Res<Condition> {
        let mut fields = Fields::default();
        fields.read(token.ok_or(Unsupported)?)?;
        let expression = |name: &str| self.expression(fields.token(name)?);
        let negate = |x: Condition| Condition::Not(Box::new(x));
        let like = || -> Res<Condition> {
            let left = expression("left")?;
            Ok(match expression("right")? {
                Expression::Constant(pattern) => {
                    Condition::ConstantLike(left, LikePattern::new(&pattern.raw_value()?)?)
                }
                right => Condition::Like(left, right),
            })
        };
        Ok(match text_property(&fields, "conditionType")?.as_str() {
            "binary" => {
                let operator = match text_property(&fields, "operator")?.as_str() {
                    "=" => Operator::Equal,
                    "!=" | "<>" => Operator::NotEqual,
                    "<" => Operator::Less,
                    "<=" => Operator::LessOrEqual,
                    ">" => Operator::Greater,
                    ">=" => Operator::GreaterOrEqual,
                    _ => return Err(Unsupported),
                };
                Condition::Binary(operator, expression("left")?, expression("right")?)
            }
            "isNull" => Condition::IsNull(expression("expr")?),
            "isNotNull" => negate(Condition::IsNull(expression("expr")?)),
            "isEmpty" => Condition::IsEmpty(expression("expr")?),
            "isNotEmpty" => negate(Condition::IsEmpty(expression("expr")?)),
            "and" => Condition::And(self.conditions(fields.token("conditions")?)?),
            "or" => Condition::Or(self.conditions(fields.token("conditions")?)?),
            "like" => like()?,
            "notLike" => negate(like()?),
            "not" => negate(self.condition(fields.token("condition")?)?),
            "in" => {
                let items = array_items(fields.token("values")?)?;
                let values = items.into_iter().map(|x| Js::parse(x).map(Js::into_owned));
                Condition::In(expression("expr")?, values.collect::<Res<_>>()?)
            }
            "anyColumnPass" if !self.has_placeholder => {
                let condition = fields.token("placeholderCondition")?.ok_or(Unsupported)?;
                // JS fails on nulls when replacing the placeholder
                let parsed = serde_json::from_str(condition).map_err(|_| Unsupported)?;
                if contains_null(&parsed) {
                    return Err(Unsupported);
                }
                let compiler = Compiler {
                    has_placeholder: true,
                };
                Condition::AnyColumn(Box::new(compiler.condition(Some(condition))?))
            }
            _ => return Err(Unsupported),
        })
    }
}

impl Expression {
    fn evaluate<'a>(&'a self, row: &Fields<'a>, placeholder: Option<&'a str>) -> Res<Js<'a>> {
        match self {
            Expression::Column(name) => {
                let token = row.token(name)?;
                // lodash uses the name as a path, when there is no such property
                if token.is_none() && name.contains(['.', '[']) {
                    return Err(Unsupported);
                }
                token.map_or(Ok(Js::Undefined), Js::parse)
            }
            Expression::Placeholder => Js::parse(placeholder.ok_or(Unsupported)?),
            Expression::Constant(value) => Ok(value.clone()),
        }
    }
}

impl Condition {
    pub fn compile(text: &str) -> Res<Condition> {
        Compiler {
            has_placeholder: false,
        }
        .condition(Some(text))
    }

    pub fn evaluate(&self, row: &Fields) -> Res<bool> {
        self.evaluate_column(row, None)
    }

    fn evaluate_column<'a>(&'a self, row: &Fields<'a>, column: Option<&'a str>) -> Res<bool> {
        let evaluate = |x: &'a Expression| x.evaluate(row, column);
        match self {
            Condition::Binary(operator, left, right) => {
                let left = evaluate(left)?.raw_value()?;
                let right = evaluate(right)?.raw_value()?;
                Ok(match operator {
                    Operator::Equal => loose_equals(&left, &right)?,
                    Operator::NotEqual => !loose_equals(&left, &right)?,
                    operator => {
                        let order = relational_compare(left, right)?;
                        match operator {
                            Operator::Less => order == Some(Ordering::Less),
                            Operator::LessOrEqual => order.is_some_and(Ordering::is_le),
                            Operator::Greater => order == Some(Ordering::Greater),
                            _ => order.is_some_and(Ordering::is_ge),
                        }
                    }
                })
            }
            Condition::IsNull(expression) => Ok(evaluate(expression)?.is_nullish()),
            Condition::IsEmpty(expression) => {
                let value = evaluate(expression)?;
                Ok(value.is_nullish() || js_trim(&value.text()?).is_empty())
            }
            Condition::ConstantLike(left, pattern) => {
                pattern.matches(&evaluate(left)?.raw_value()?)
            }
            Condition::Like(left, right) => {
                let left = evaluate(left)?.raw_value()?;
                LikePattern::new(&evaluate(right)?.raw_value()?)?.matches(&left)
            }
            Condition::In(expression, values) => {
                let value = evaluate(expression)?.raw_value()?;
                for item in values {
                    if loose_equals(item, &value)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            Condition::And(items) => {
                for item in items {
                    if !item.evaluate_column(row, column)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            Condition::Or(items) => {
                for item in items {
                    if item.evaluate_column(row, column)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            Condition::Not(item) => Ok(!item.evaluate_column(row, column)?),
            Condition::AnyColumn(item) => {
                for index in 0..row.len() {
                    if item.evaluate_column(row, Some(row.token_at(index)))?
                        && row.value_at(index)?.is_some()
                    {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
        }
    }
}

/// Port of isLike. It works as a regular expression with the flag "i", so `%` doesn't match line breaks.
pub struct LikePattern {
    /// Texts separated by `%`, None for an empty pattern, which never matches
    segments: Option<Vec<Vec<u8>>>,
    is_ascii: bool,
}

/// Case insensitive form of a character in regular expressions without the flag "u"
fn canonicalize(ch: char) -> char {
    if ch.is_ascii() {
        return ch.to_ascii_uppercase();
    }
    let mut upper = ch.to_uppercase();
    match (upper.next(), upper.next()) {
        (Some(x), None) if !x.is_ascii() && u32::from(ch) < 0x10000 && u32::from(x) < 0x10000 => x,
        _ => ch,
    }
}

fn find(text: &[u8], pattern: &[u8], is_ascii: bool) -> Option<usize> {
    let Some(&first) = pattern.first() else {
        return Some(0);
    };
    let other = if is_ascii {
        first.to_ascii_lowercase()
    } else {
        first
    };
    let mut start = 0;
    while start + pattern.len() <= text.len() {
        let last = text.len() - pattern.len() + 1;
        start += memchr2(first, other, &text[start..last])?;
        if equals(&text[start..start + pattern.len()], pattern, is_ascii) {
            return Some(start);
        }
        start += 1;
    }
    None
}

fn equals(text: &[u8], pattern: &[u8], is_ascii: bool) -> bool {
    if is_ascii {
        text.eq_ignore_ascii_case(pattern)
    } else {
        text == pattern
    }
}

fn has_line_break(text: &[u8]) -> bool {
    memchr2(b'\n', b'\r', text).is_some()
        || memchr::memmem::find(text, "\u{2028}".as_bytes()).is_some()
        || memchr::memmem::find(text, "\u{2029}".as_bytes()).is_some()
}

impl LikePattern {
    fn new(pattern: &Js) -> Res<LikePattern> {
        let mut res = LikePattern {
            segments: None,
            is_ascii: true,
        };
        if !pattern.is_truthy() {
            return Ok(res);
        }
        if !matches!(pattern, Js::Str(_) | Js::Num(_)) {
            return Err(Unsupported);
        }
        let text: String = pattern.text()?.chars().map(canonicalize).collect();
        res.is_ascii = text.is_ascii();
        res.segments = Some(text.split('%').map(|x| x.into()).collect());
        Ok(res)
    }

    fn matches(&self, value: &Js) -> Res<bool> {
        let Some(segments) = self.segments.as_ref().filter(|_| value.is_truthy()) else {
            return Ok(false);
        };
        let text = value.text()?;
        if self.is_ascii {
            // other characters never have an ASCII canonical form
            return Ok(self.matches_text(segments, text.as_bytes()));
        }
        let text: String = text.chars().map(canonicalize).collect();
        Ok(self.matches_text(segments, text.as_bytes()))
    }

    fn matches_text(&self, segments: &[Vec<u8>], text: &[u8]) -> bool {
        let (first, others) = segments.split_first().expect("split returns an item");
        let Some((last, middle)) = others.split_last() else {
            return text.len() == first.len() && equals(text, first, self.is_ascii);
        };
        if text.len() < first.len() + last.len()
            || !equals(&text[..first.len()], first, self.is_ascii)
        {
            return false;
        }
        let end = text.len() - last.len();
        if !equals(&text[end..], last, self.is_ascii) {
            return false;
        }
        let mut position = first.len();
        for segment in middle {
            let Some(length) = find(&text[position..end], segment, self.is_ascii) else {
                return false;
            };
            if has_line_break(&text[position..position + length]) {
                return false;
            }
            position += length + segment.len();
        }
        !has_line_break(&text[position..end])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn like() {
        let is_like = |text: &'static str, pattern: &'static str| {
            let pattern = LikePattern::new(&Js::Str(pattern.into())).unwrap();
            pattern.matches(&Js::Str(text.into())).unwrap()
        };
        assert!(is_like("Hello World", "%o w%"));
        assert!(is_like("Hello World", "HELLO%"));
        assert!(!is_like("Hello World", "hello"));
        assert!(is_like("aba", "a%a"));
        assert!(!is_like("a", "a%a"));
        assert!(is_like("Žluť", "ž%Ť"));
        assert!(!is_like("a\nb", "a%b"));
        assert!(is_like("a\nb", "a\n%"));
        assert!(!is_like("a\u{2028}b", "a%b"));
        assert!(!is_like("\u{17f}", "s"));
        assert!(!is_like("", "%"));
    }
}
