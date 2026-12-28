//! Port of the SQL parser from statement.js of node-oracledb. It finds only the type of the statement and bind
//! variables.

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Statement {
    pub is_query: bool,
    pub is_plsql: bool,
    is_dml: bool,
    is_ddl: bool,
    is_returning: bool,
    pub bind_names: Vec<String>,
}

struct Parser {
    chars: Vec<char>,
    position: usize,
}

/// The JS parser works with parts of surrogate pairs, which are not letters.
fn is_letter(c: char) -> bool {
    c.is_ascii_alphabetic() || (!c.is_ascii() && c < '\u{10000}' && c.is_alphabetic())
}

fn is_number(c: char) -> bool {
    c < '\u{10000}' && c.is_numeric() && !is_letter(c)
}

impl Parser {
    fn peek(&self, offset: usize) -> Option<char> {
        self.chars.get(self.position + offset).copied()
    }

    /// Position stays at the last character of the skipped text, or behind the end of SQL.
    fn skip_until(&mut self, quote: char) {
        self.position += 1;
        while self.peek(0).is_some_and(|x| x != quote) {
            self.position += 1;
        }
    }

    fn skip_q_string(&mut self) {
        self.position += 1;
        let Some(separator) = self.peek(0) else {
            return;
        };
        let separator = match separator {
            '[' => ']',
            '{' => '}',
            '(' => ')',
            '<' => '>',
            other => other,
        };
        self.position += 1;
        let mut is_exiting = false;
        while let Some(c) = self.peek(0) {
            if !is_exiting && c == separator {
                is_exiting = true;
            } else if is_exiting {
                if c == '\'' {
                    break;
                }
                if c != separator {
                    is_exiting = false;
                }
            }
            self.position += 1;
        }
    }

    fn skip_line_comment(&mut self) {
        if self.peek(1).is_some_and(|x| x != '-') {
            return;
        }
        self.position += 1;
        while self.peek(0).is_some_and(|x| x != '\n') {
            self.position += 1;
        }
    }

    fn skip_block_comment(&mut self) {
        if self.peek(1) != Some('*') {
            return;
        }
        let mut is_exiting = false;
        for index in self.position + 2..self.chars.len() {
            match self.chars[index] {
                '*' => is_exiting = true,
                '/' if is_exiting => {
                    self.position = index;
                    return;
                }
                _ => is_exiting = false,
            }
        }
    }

    fn bind_name(&mut self) -> Option<String> {
        let mut start = self.position + 1;
        while self.chars.get(start).is_some_and(|x| x.is_whitespace()) {
            start += 1;
        }
        let first = *self.chars.get(start)?;
        let rest = &self.chars[start + 1..];
        let find_end = |is_end: &dyn Fn(char) -> bool| rest.iter().position(|x| is_end(*x));
        if first == '"' {
            let end = find_end(&|x| x == '"');
            if let Some(end) = end {
                self.position = start + 1 + end;
            }
            return Some(rest[..end.unwrap_or(rest.len())].iter().collect());
        }
        let is_digits = is_number(first);
        if !is_digits && !is_letter(first) {
            return None;
        }
        let end = if is_digits {
            find_end(&|x| !is_number(x))
        } else {
            find_end(&|x| !is_letter(x) && !is_number(x) && !matches!(x, '$' | '_' | '#'))
        };
        if let Some(end) = end {
            self.position = start + end;
        }
        let name: String = self.chars[start..=start + end.unwrap_or(rest.len())]
            .iter()
            .collect();
        Some(if is_digits { name } else { name.to_uppercase() })
    }
}

impl Statement {
    pub fn parse(sql: &str) -> Statement {
        let mut statement = Statement::default();
        let mut parser = Parser {
            chars: sql.chars().collect(),
            position: 0,
        };
        let mut has_type = false;
        let mut is_returning_found = false;
        let mut was_string = false;
        let mut word_start = None;
        let mut last = '\0';
        while let Some(c) = parser.peek(0) {
            if is_letter(c) {
                word_start = word_start.or(Some(parser.position));
            } else if let Some(start) = word_start.take() {
                let word = &parser.chars[start..parser.position];
                if !has_type {
                    let keyword: String = word.iter().collect();
                    statement.set_type(&keyword.to_uppercase());
                    has_type = true;
                    if statement.is_ddl {
                        break;
                    }
                } else if statement.is_dml && word.len() <= 9 {
                    let keyword = word.iter().collect::<String>().to_uppercase();
                    match keyword.as_str() {
                        "RETURNING" | "RETURN" => is_returning_found = true,
                        "INTO" if is_returning_found => statement.is_returning = true,
                        _ => {}
                    }
                }
            }
            if c == '\'' {
                was_string = true;
                if matches!(last, 'q' | 'Q') {
                    parser.skip_q_string();
                } else {
                    parser.skip_until(c);
                }
            } else if !c.is_whitespace() {
                match c {
                    '-' => parser.skip_line_comment(),
                    '/' => parser.skip_block_comment(),
                    '"' => parser.skip_until(c),
                    ':' if !was_string => {
                        if let Some(name) = parser.bind_name() {
                            if !statement.is_plsql || !statement.bind_names.contains(&name) {
                                statement.bind_names.push(name);
                            }
                        }
                    }
                    _ => {}
                }
                was_string = false;
            }
            parser.position += 1;
            last = c;
        }
        if !has_type {
            statement.set_type(&sql.to_uppercase());
        }
        statement
    }

    fn set_type(&mut self, keyword: &str) {
        match keyword {
            "DECLARE" | "CALL" | "BEGIN" => self.is_plsql = true,
            "SELECT" | "WITH" => self.is_query = true,
            "INSERT" | "UPDATE" | "DELETE" | "MERGE" => self.is_dml = true,
            "ALTER" | "CREATE" | "DROP" | "ANALYZE" | "AUDIT" | "COMMENT" | "GRANT" | "REVOKE"
            | "TRUNCATE" => self.is_ddl = true,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn binds(sql: &str) -> String {
        Statement::parse(sql).bind_names.join(",")
    }

    #[test]
    fn types() {
        assert!(Statement::parse("select 1 from dual").is_query);
        assert!(Statement::parse("-- x\n/* create */ (with a as (select 1) select 1)").is_query);
        assert!(Statement::parse("begin null; end;").is_plsql);
        assert!(!Statement::parse("commit").is_query);
        assert!(Statement::parse("select").is_query);
    }

    #[test]
    fn bind_variables() {
        assert_eq!(
            binds("select :a, : b1$ , :\"x y\", :1a from t where x=:a"),
            "A,B1$,x y,1,A"
        );
        assert_eq!(binds("begin :a := :a + :b; end;"), "A,B");
        assert_eq!(
            binds("select ':a', q'[it's :b]', \":c\", 1 /* :d */ -- :e\n, 2/1 from t"),
            ""
        );
        assert_eq!(
            binds("create trigger t before insert on x begin :new.a := 1; end;"),
            ""
        );
        assert_eq!(binds("select ':a':b, '1' :c from t"), "");
        assert_eq!(binds("select 5-:a, 5/:b from t"), "A,B");
        assert_eq!(binds("select :a"), "A");
        assert_eq!(binds("select 1 from t where a = :ěš"), "ĚŠ");
    }
}
