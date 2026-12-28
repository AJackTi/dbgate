//! Port of dbgate-sqltree `dumpSqlSelect` for the PostgreSQL dialect.
//!
//! Output has to be exactly the same as from the JS implementation, see rust/test/sqltree-parity.js.

use base64::Engine;
use serde_json::Value;

pub fn quote_identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

pub fn quote_string(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

pub fn select_to_sql(select: &Value) -> Result<String, String> {
    let mut dumper = Dumper::default();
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
fn js_to_string(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(x) => x.clone(),
        Value::Number(x) if x.is_f64() => ryu_js::Buffer::new()
            .format(x.as_f64().unwrap_or_default())
            .to_string(),
        other => other.to_string(),
    }
}

fn as_items(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

#[derive(Default)]
struct Dumper {
    s: String,
    indent: usize,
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
        let quoted = quote_identifier(&js_to_string(name));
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
        self.put(&format!("e'\\\\x{hex}'"));
    }

    fn put_value(&mut self, value: &Value) -> DumpResult {
        match value {
            Value::Null => self.put("NULL"),
            Value::Bool(true) => self.put("true"),
            Value::Bool(false) => self.put("false"),
            Value::String(x) => self.put(&quote_string(x)),
            Value::Number(_) => self.put(&js_to_string(value)),
            Value::Array(_) => self.put(&quote_string(&value.to_string())),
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
                    self.put(&quote_string(&value.to_string()));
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
        self.from_clause(&cmd["from"])?;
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
            let range = &cmd["range"];
            self.put(&format!(
                "LIMIT {} OFFSET {} ",
                js_to_string(&range["limit"]),
                js_to_string(&range["offset"])
            ));
        }
        if is_truthy(&cmd["topRecords"]) {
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

    fn from_clause(&mut self, from: &Value) -> DumpResult {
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
            "value" => self.put_value(&expr["value"])?,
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
            "isEmpty" => {
                self.put("TRIM(");
                self.expression(expr)?;
                self.put(") = ''");
            }
            "isNotEmpty" => {
                self.put("TRIM(");
                self.expression(expr)?;
                self.put(") <> ''");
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
                self.put(" ILIKE ");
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
