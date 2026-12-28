//! Port of dbgate-sqltree `dumpSqlSelect` for dialects of supported databases.
//!
//! Output has to be exactly the same as from the JS implementation, see rust/test/sqltree.test.js.

use base64::Engine;
use serde_json::Value;

#[derive(Clone, Copy, PartialEq)]
pub enum Dialect {
    Postgres,
    Mysql,
    Sqlite,
    Mssql,
    Oracle,
    Clickhouse,
}

impl Dialect {
    pub fn quote_identifier(self, name: &str) -> String {
        match self {
            Dialect::Postgres | Dialect::Oracle => format!("\"{}\"", name.replace('"', "\"\"")),
            Dialect::Sqlite if !name.contains(']') => format!("[{name}]"),
            Dialect::Mssql => format!("[{}]", name.replace(']', "]]")),
            Dialect::Clickhouse => {
                format!("\"{}\"", name.replace('\\', "\\\\").replace('"', "\\\""))
            }
            Dialect::Mysql | Dialect::Sqlite => format!("`{}`", name.replace('`', "``")),
        }
    }

    pub fn quote_string(self, value: &str) -> String {
        match self {
            Dialect::Postgres | Dialect::Sqlite | Dialect::Oracle => {
                format!("'{}'", value.replace('\'', "''"))
            }
            Dialect::Mssql => {
                let prefix = if is_national(value) { "N" } else { "" };
                format!("{prefix}'{}'", value.replace('\'', "''"))
            }
            Dialect::Mysql | Dialect::Clickhouse => {
                format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
            }
        }
    }
}

/// Characters which need N prefix in SQL Server
pub fn is_national(value: &str) -> bool {
    value.chars().any(|x| x > '\u{ff}')
}

pub fn select_to_sql(select: &Value, dialect: Dialect) -> Result<String, String> {
    let mut dumper = Dumper {
        s: String::new(),
        indent: 0,
        dialect,
    };
    dumper.select(select)?;
    Ok(dumper.s)
}

/// JS truthiness
pub fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(x) => *x,
        Value::Number(x) => x.as_f64() != Some(0.0),
        Value::String(x) => !x.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// JS value.toString()
pub fn js_to_string(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(x) => x.clone(),
        Value::Number(x) if x.is_f64() => ryu_js::Buffer::new()
            .format(x.as_f64().unwrap_or_default())
            .to_string(),
        other => other.to_string(),
    }
}

/// Text of a value in a JS template string
fn template_text(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Array(items) => {
            let items: Vec<String> = items.iter().map(js_array_item).collect();
            items.join(",")
        }
        Value::Object(_) => "[object Object]".to_string(),
        other => js_to_string(other),
    }
}

fn js_array_item(value: &Value) -> String {
    if value.is_null() {
        String::new()
    } else {
        template_text(value)
    }
}

fn as_items(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

/// `2024-01-02T03:04:05+02:00` => `2024-01-02T03:04:05`
pub fn strip_time_zone(value: &str) -> &str {
    if let Some(value) = value.strip_suffix('Z') {
        return value;
    }
    let bytes = value.as_bytes();
    for (length, digits) in [(6, &[1, 2, 4, 5][..]), (5, &[1, 2, 3, 4][..])] {
        let Some(start) = bytes.len().checked_sub(length) else {
            continue;
        };
        let zone = &bytes[start..];
        if matches!(zone[0], b'+' | b'-')
            && digits.iter().all(|x| zone[*x].is_ascii_digit())
            && (length == 5 || zone[3] == b':')
        {
            return &value[..start];
        }
    }
    value
}

struct Dumper {
    s: String,
    indent: usize,
    dialect: Dialect,
}

type DumpResult = Result<(), String>;

impl Dumper {
    fn put(&mut self, text: &str) {
        self.s.push_str(text);
    }

    fn new_line(&mut self) {
        self.s.push('\n');
        self.s.push_str(&" ".repeat(2 * self.indent));
    }

    fn put_identifier(&mut self, name: &Value) {
        let quoted = self.dialect.quote_identifier(&js_to_string(name));
        self.put(&quoted);
    }

    fn put_full_name(&mut self, name: &Value) {
        if is_truthy(&name["schemaName"]) {
            self.put_identifier(&name["schemaName"]);
            self.put(".");
        }
        self.put_identifier(&name["pureName"]);
    }

    fn put_bytes(&mut self, bytes: &[u8]) {
        let hex: String = bytes.iter().map(|x| format!("{x:02X}")).collect();
        self.put(&match self.dialect {
            Dialect::Postgres => format!("e'\\\\x{hex}'"),
            Dialect::Mysql => format!("unhex('{hex}')"),
            Dialect::Sqlite => format!("x'{hex}'"),
            Dialect::Mssql => format!("0x{hex}"),
            Dialect::Oracle => format!("HEXTORAW('{hex}')"),
            Dialect::Clickhouse => "NULL".to_string(),
        });
    }

    fn put_string(&mut self, value: &str) {
        let quoted = self.dialect.quote_string(value);
        self.put(&quoted);
    }

    /// Port of putValue(value, dataType)
    fn put_typed_value(&mut self, value: &Value, data_type: &Value) -> DumpResult {
        if self.dialect == Dialect::Oracle {
            let function = match data_type.as_str().map(str::to_lowercase).as_deref() {
                Some("timestamp") => "TO_TIMESTAMP",
                Some("date") => "TO_DATE",
                _ => return self.put_value(value),
            };
            if value.is_null() {
                return self.put_value(value);
            }
            let text = self.dialect.quote_string(&template_text(value));
            self.put(&format!("{function}({text}, 'YYYY-MM-DD\"T\"HH24:MI:SS')"));
            return Ok(());
        }
        let is_date = data_type
            .as_str()
            .is_some_and(|x| x.to_lowercase().contains("date"));
        match value {
            Value::String(x) if is_date && self.dialect == Dialect::Mysql => {
                self.put_string(strip_time_zone(x));
                Ok(())
            }
            _ => self.put_value(value),
        }
    }

    fn put_value(&mut self, value: &Value) -> DumpResult {
        match value {
            Value::Null => self.put("NULL"),
            Value::Bool(x) => self.put(match (self.dialect, x) {
                (Dialect::Postgres, true) => "true",
                (Dialect::Postgres, false) => "false",
                (_, true) => "1",
                (_, false) => "0",
            }),
            Value::String(x) => self.put_string(x),
            Value::Number(_) => self.put(&js_to_string(value)),
            Value::Array(_) => self.put_string(&value.to_string()),
            Value::Object(_) => {
                if value["type"] == "Buffer" && value["data"].is_array() {
                    let bytes: Vec<u8> = as_items(&value["data"])
                        .iter()
                        .map(|x| x.as_u64().unwrap_or(0) as u8)
                        .collect();
                    self.put_bytes(&bytes);
                } else if is_truthy(&value["$binary"]["base64"]) {
                    let encoded = value["$binary"]["base64"].as_str().unwrap_or_default();
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(encoded)
                        .map_err(|e| format!("Invalid base64 value: {e}"))?;
                    self.put_bytes(&bytes);
                } else if is_truthy(&value["$bigint"]) {
                    self.put(&js_to_string(&value["$bigint"]));
                } else if is_truthy(&value["$decimal"]) {
                    self.put(&js_to_string(&value["$decimal"]));
                } else {
                    self.put_string(&value.to_string());
                }
            }
        }
        Ok(())
    }

    fn put_list(
        &mut self,
        separator: &str,
        items: &Value,
        mut put_item: impl FnMut(&mut Self, &Value) -> DumpResult,
    ) -> DumpResult {
        for (index, item) in as_items(items).iter().enumerate() {
            if index > 0 {
                self.put(separator);
            }
            put_item(self, item)?;
        }
        Ok(())
    }

    fn select(&mut self, cmd: &Value) -> DumpResult {
        self.put("SELECT ");
        if is_truthy(&cmd["distinct"]) {
            self.put("DISTINCT ");
        }
        let has_top = matches!(self.dialect, Dialect::Mssql | Dialect::Oracle);
        if has_top && is_truthy(&cmd["topRecords"]) {
            self.put(&format!("TOP {} ", js_to_string(&cmd["topRecords"])));
        }
        if is_truthy(&cmd["selectAll"]) {
            self.put("* ");
        }
        if !as_items(&cmd["columns"]).is_empty() {
            if is_truthy(&cmd["selectAll"]) {
                self.new_line();
                self.put(",");
            }
            self.indent += 1;
            self.new_line();
            for (index, column) in as_items(&cmd["columns"]).iter().enumerate() {
                if index > 0 {
                    self.put(",");
                    self.new_line();
                }
                self.expression(column)?;
                if is_truthy(&column["alias"]) {
                    self.put(" AS ");
                    self.put_identifier(&column["alias"]);
                }
            }
            self.new_line();
            self.indent -= 1;
        }
        self.put("FROM ");
        self.source_clause(&cmd["from"])?;
        if is_truthy(&cmd["where"]) {
            self.new_line();
            self.put("WHERE ");
            self.condition(&cmd["where"])?;
            self.new_line();
        }
        if is_truthy(&cmd["groupBy"]) {
            self.new_line();
            self.put("GROUP BY ");
            self.put_list(", ", &cmd["groupBy"], Self::expression)?;
            self.new_line();
        }
        if is_truthy(&cmd["having"]) {
            self.new_line();
            self.put("HAVING ");
            self.condition(&cmd["having"])?;
            self.new_line();
        }
        if is_truthy(&cmd["orderBy"]) {
            self.new_line();
            self.put("ORDER BY ");
            self.put_list(", ", &cmd["orderBy"], Self::order_by_item)?;
            self.new_line();
        }
        if is_truthy(&cmd["range"]) {
            let limit = js_to_string(&cmd["range"]["limit"]);
            let offset = js_to_string(&cmd["range"]["offset"]);
            self.put(&match self.dialect {
                Dialect::Mssql | Dialect::Oracle => {
                    format!("OFFSET {offset} ROWS FETCH NEXT {limit} ROWS ONLY")
                }
                _ => format!("LIMIT {limit} OFFSET {offset} "),
            });
        }
        if !has_top && is_truthy(&cmd["topRecords"]) {
            self.put(&format!("LIMIT {} ", js_to_string(&cmd["topRecords"])));
        }
        Ok(())
    }

    fn order_by_item(&mut self, item: &Value) -> DumpResult {
        self.expression(item)?;
        self.put(" ");
        self.put(&js_to_string(&item["direction"]).to_uppercase());
        Ok(())
    }

    fn source_clause(&mut self, from: &Value) -> DumpResult {
        self.source_definition(from)?;
        self.put(" ");
        for relation in as_items(&from["relations"]) {
            self.new_line();
            self.put(" ");
            self.put(&js_to_string(&relation["joinType"]).to_uppercase());
            self.put(" ");
            self.source_definition(relation)?;
            if !as_items(&relation["conditions"]).is_empty() {
                self.put(" ON ");
                self.put_list(" AND ", &relation["conditions"], Self::condition)?;
            }
        }
        Ok(())
    }

    fn source_definition(&mut self, source: &Value) -> DumpResult {
        let sources = ["name", "subQuery", "subQueryString"]
            .iter()
            .filter(|x| !source[**x].is_null())
            .count();
        if sources != 1 {
            return Err("sqltree.Source should have exactly one source".to_string());
        }
        if !source["name"].is_null() {
            self.put_full_name(&source["name"]);
        }
        if is_truthy(&source["subQuery"]) {
            self.put("(");
            self.select(&source["subQuery"])?;
            self.put(")");
        }
        if is_truthy(&source["subQueryString"]) {
            self.put("(");
            self.put(&js_to_string(&source["subQueryString"]));
            self.put(")");
        }
        if is_truthy(&source["alias"]) {
            self.put(" ");
            self.put_identifier(&source["alias"]);
        }
        Ok(())
    }

    fn expression(&mut self, expr: &Value) -> DumpResult {
        match expr["exprType"].as_str().unwrap_or_default() {
            "column" => {
                let source = &expr["source"];
                if is_truthy(&source["alias"]) {
                    self.put_identifier(&source["alias"]);
                    self.put(".");
                } else if is_truthy(&source["name"]) {
                    self.put_full_name(&source["name"]);
                    self.put(".");
                }
                self.put_identifier(&expr["columnName"]);
            }
            "placeholder" => self.put("{PLACEHOLDER}"),
            "value" => self.put_typed_value(&expr["value"], &expr["dataType"])?,
            "raw" => self.put(&js_to_string(&expr["sql"])),
            "unaryRaw" => {
                self.put(&js_to_string(&expr["beforeSql"]));
                self.expression(&expr["expr"])?;
                self.put(&js_to_string(&expr["afterSql"]));
            }
            "call" => {
                self.put(&js_to_string(&expr["func"]));
                self.put("(");
                if is_truthy(&expr["argsPrefix"]) {
                    self.put(&js_to_string(&expr["argsPrefix"]));
                    self.put(" ");
                }
                self.put_list(",", &expr["args"], Self::expression)?;
                self.put(")");
            }
            "methodCall" => {
                self.expression(&expr["thisObject"])?;
                self.put(".");
                self.put(&js_to_string(&expr["method"]));
                self.put("(");
                self.put_list(",", &expr["args"], Self::expression)?;
                self.put(")");
            }
            "transform" => self.transform(&expr["transform"], &expr["expr"])?,
            "rowNumber" => {
                self.put(" ROW_NUMBER() OVER (ORDER BY ");
                self.put_list(", ", &expr["orderBy"], Self::order_by_item)?;
                self.put(")");
            }
            "select" => {
                self.put("(");
                self.select(&expr["select"])?;
                self.put(")");
            }
            // JS implementation ignores unknown nodes, which leads to invalid SQL
            other => return Err(format!("Unsupported expression type: {other}")),
        }
        Ok(())
    }

    fn transform(&mut self, transform: &Value, expr: &Value) -> DumpResult {
        let transform = transform.as_str().unwrap_or_default();
        match self.dialect {
            Dialect::Postgres => {}
            Dialect::Mysql => return self.transform_mysql(transform, expr),
            Dialect::Sqlite => return self.transform_sqlite(transform, expr),
            Dialect::Mssql => return self.transform_mssql(transform, expr),
            Dialect::Oracle => return self.transform_oracle(transform, expr),
            Dialect::Clickhouse => return self.expression(expr),
        }
        let (before, after) = match transform {
            "GROUP:YEAR" | "YEAR" => ("EXTRACT(YEAR FROM ".to_string(), ")"),
            "MONTH" => ("EXTRACT(MONTH FROM ".to_string(), ")"),
            "DAY" => ("EXTRACT(DAY FROM ".to_string(), ")"),
            "GROUP:MONTH" => ("TO_CHAR(".to_string(), ", 'YYYY-MM')"),
            "GROUP:DAY" => ("TO_CHAR(".to_string(), ", 'YYYY-MM-DD')"),
            "TRUNC:YEAR" | "TRUNC:MONTH" | "TRUNC:WEEK" | "TRUNC:DAY" | "TRUNC:HOUR"
            | "TRUNC:MINUTE" => (
                format!(
                    "TO_CHAR(DATE_TRUNC('{}', ",
                    transform["TRUNC:".len()..].to_lowercase()
                ),
                "), 'YYYY-MM-DD HH24:MI:SS')",
            ),
            _ => (String::new(), ""),
        };
        self.put(&before);
        self.expression(expr)?;
        self.put(after);
        Ok(())
    }

    fn transform_mysql(&mut self, transform: &str, expr: &Value) -> DumpResult {
        let (before, after) = match transform {
            "GROUP:YEAR" | "YEAR" => ("YEAR(", ")"),
            "MONTH" => ("MONTH(", ")"),
            "DAY" => ("DAY(", ")"),
            "GROUP:MONTH" => ("DATE_FORMAT(", ", '%Y-%m')"),
            "GROUP:DAY" => ("DATE_FORMAT(", ", '%Y-%m-%d')"),
            "TRUNC:YEAR" => ("DATE_FORMAT(", ", '%Y-01-01 00:00:00')"),
            "TRUNC:MONTH" => ("DATE_FORMAT(", ", '%Y-%m-01 00:00:00')"),
            "TRUNC:DAY" => ("DATE_FORMAT(", ", '%Y-%m-%d 00:00:00')"),
            "TRUNC:HOUR" => ("DATE_FORMAT(", ", '%Y-%m-%d %H:00:00')"),
            "TRUNC:MINUTE" => ("DATE_FORMAT(", ", '%Y-%m-%d %H:%i:00')"),
            "TRUNC:WEEK" => {
                self.put("DATE_FORMAT(DATE_SUB(");
                self.expression(expr)?;
                (", INTERVAL WEEKDAY(", ") DAY), '%Y-%m-%d 00:00:00')")
            }
            _ => ("", ""),
        };
        self.put(before);
        self.expression(expr)?;
        self.put(after);
        Ok(())
    }

    fn transform_mssql(&mut self, transform: &str, expr: &Value) -> DumpResult {
        // expression is put between the parts
        let parts: &[&str] = match transform {
            "GROUP:YEAR" | "YEAR" => &["DATEPART(YEAR, ", ")"],
            "MONTH" => &["DATEPART(MONTH, ", ")"],
            "DAY" => &["DATEPART(DAY, ", ")"],
            "GROUP:MONTH" => &[
                "CONVERT(VARCHAR(100), DATEPART(YEAR, ",
                ")) + '-' + right('0' + CONVERT(VARCHAR(100), DATEPART(MONTH, ",
                ")), 2)",
            ],
            "GROUP:DAY" => &[
                "CONVERT(VARCHAR(100), DATEPART(YEAR, ",
                ")) + '-' + RIGHT('0' + CONVERT(VARCHAR(100), DATEPART(MONTH, ",
                ")), 2)+'-' + RIGHT('0' + CONVERT(VARCHAR(100), DATEPART(DAY, ",
                ")), 2)",
            ],
            "TRUNC:YEAR" => &["CONVERT(VARCHAR(19), DATEFROMPARTS(YEAR(", "), 1, 1), 120)"],
            "TRUNC:MONTH" => &[
                "CONVERT(VARCHAR(19), DATEFROMPARTS(YEAR(",
                "), MONTH(",
                "), 1), 120)",
            ],
            "TRUNC:WEEK" => &[
                "CONVERT(VARCHAR(19), DATEADD(DAY, -((DATEPART(WEEKDAY, ",
                ") + @@DATEFIRST - 2) % 7), CAST(",
                " AS DATE)), 120)",
            ],
            "TRUNC:DAY" => &["CONVERT(VARCHAR(19), CAST(", " AS DATE), 120)"],
            "TRUNC:HOUR" => &[
                "CONVERT(VARCHAR(19), DATEADD(HOUR, DATEDIFF(HOUR, 0, ",
                "), 0), 120)",
            ],
            "TRUNC:MINUTE" => &[
                "CONVERT(VARCHAR(19), DATEADD(MINUTE, DATEDIFF(MINUTE, 0, ",
                "), 0), 120)",
            ],
            _ => &["", ""],
        };
        for (index, part) in parts.iter().enumerate() {
            if index > 0 {
                self.expression(expr)?;
            }
            self.put(part);
        }
        Ok(())
    }

    fn transform_oracle(&mut self, transform: &str, expr: &Value) -> DumpResult {
        let format = match transform {
            "TRUNC:YEAR" => "YYYY",
            "TRUNC:MONTH" => "MM",
            "TRUNC:WEEK" => "IW",
            "TRUNC:DAY" => "DD",
            "TRUNC:HOUR" => "HH24",
            "TRUNC:MINUTE" => "MI",
            _ => return self.expression(expr),
        };
        self.put("TO_CHAR(TRUNC(");
        self.expression(expr)?;
        self.put(&format!(", '{format}'), 'YYYY-MM-DD HH24:MI:SS')"));
        Ok(())
    }

    fn transform_sqlite(&mut self, transform: &str, expr: &Value) -> DumpResult {
        let (format, modifiers) = match transform {
            "TRUNC:YEAR" => ("%Y-01-01 00:00:00", ""),
            "TRUNC:MONTH" => ("%Y-%m-01 00:00:00", ""),
            "TRUNC:DAY" => ("%Y-%m-%d 00:00:00", ""),
            "TRUNC:HOUR" => ("%Y-%m-%d %H:00:00", ""),
            "TRUNC:MINUTE" => ("%Y-%m-%d %H:%M:00", ""),
            "TRUNC:WEEK" => ("%Y-%m-%d 00:00:00", ", 'weekday 0', '-6 days'"),
            _ => return self.expression(expr),
        };
        self.put(&format!("STRFTIME('{format}', "));
        // dates can be stored also as Unix time in milliseconds or seconds
        for (keyword, minimum, divisor) in [
            ("CASE WHEN", "100000000000", " / 1000"),
            ("WHEN", "100000000", ""),
        ] {
            self.put(&format!("{keyword} TYPEOF("));
            self.expression(expr)?;
            self.put(") IN ('integer', 'real') AND ");
            self.expression(expr)?;
            self.put(&format!(" > {minimum} THEN DATETIME("));
            self.expression(expr)?;
            self.put(&format!("{divisor}, 'unixepoch') "));
        }
        self.put("ELSE ");
        self.expression(expr)?;
        self.put(&format!(" END{modifiers})"));
        Ok(())
    }

    fn condition(&mut self, condition: &Value) -> DumpResult {
        let expr = &condition["expr"];
        match condition["conditionType"].as_str().unwrap_or_default() {
            "binary" => {
                self.expression(&condition["left"])?;
                self.put(&format!(" {} ", js_to_string(&condition["operator"])));
                self.expression(&condition["right"])?;
            }
            "isNull" => {
                self.expression(expr)?;
                self.put(" IS NULL");
            }
            "isNotNull" => {
                self.expression(expr)?;
                self.put(" IS NOT NULL");
            }
            kind @ ("isEmpty" | "isNotEmpty") => {
                let data_type = expr["dataType"].as_str().unwrap_or_default().to_lowercase();
                // these types cannot be used in TRIM
                let uses_length = self.dialect == Dialect::Mssql
                    && ["text", "ntext", "image"].contains(&data_type.as_str());
                self.put(if uses_length { "DATALENGTH(" } else { "TRIM(" });
                self.expression(expr)?;
                self.put(match (uses_length, kind) {
                    (true, "isEmpty") => ") = 0",
                    (true, _) => ") > 0",
                    (false, "isEmpty") => ") = ''",
                    (false, _) => ") <> ''",
                });
            }
            operator @ ("and" | "or") => {
                let separator = format!(" {} ", operator.to_uppercase());
                self.put_list(&separator, &condition["conditions"], |this, item| {
                    this.put("(");
                    this.condition(item)?;
                    this.put(")");
                    Ok(())
                })?;
            }
            "like" => {
                self.expression(&condition["left"])?;
                self.put(match self.dialect {
                    Dialect::Postgres => " ILIKE ",
                    _ => " LIKE ",
                });
                self.expression(&condition["right"])?;
            }
            "notLike" => {
                self.expression(&condition["left"])?;
                self.put(" NOT LIKE ");
                self.expression(&condition["right"])?;
            }
            "not" => {
                self.put("NOT (");
                self.condition(&condition["condition"])?;
                self.put(")");
            }
            "exists" => {
                self.put("EXISTS (");
                self.select(&condition["subQuery"])?;
                self.put(")");
            }
            "notExists" => {
                self.put("NOT EXISTS (");
                self.select(&condition["subQuery"])?;
                self.put(")");
            }
            "between" => {
                self.expression(expr)?;
                self.put(" BETWEEN ");
                self.expression(&condition["left"])?;
                self.put(" AND ");
                self.expression(&condition["right"])?;
            }
            "expression" => self.expression(expr)?,
            kind @ ("in" | "notIn") => {
                self.expression(expr)?;
                self.put(if kind == "in" { " IN (" } else { " NOT IN (" });
                self.put_list(", ", &condition["values"], Self::put_value)?;
                self.put(")");
            }
            "rawTemplate" => {
                let template = js_to_string(&condition["templateSql"]);
                for (index, part) in template.split("$$").enumerate() {
                    if index > 0 {
                        self.expression(expr)?;
                    }
                    self.put(part);
                }
            }
            other => return Err(format!("Unsupported condition type: {other}")),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::strip_time_zone;

    #[test]
    fn time_zones() {
        assert_eq!(
            strip_time_zone("2024-01-02T03:04:05Z"),
            "2024-01-02T03:04:05"
        );
        assert_eq!(
            strip_time_zone("2024-01-02 03:04+02:00"),
            "2024-01-02 03:04"
        );
        assert_eq!(strip_time_zone("2024-01-02 03:04-0230"), "2024-01-02 03:04");
        assert_eq!(strip_time_zone("2024-01-02"), "2024-01-02");
        assert_eq!(strip_time_zone("é+1"), "é+1");
    }
}
